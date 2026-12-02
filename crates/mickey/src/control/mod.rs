//! The control channel of `mickey source` (PRD 0007): a Unix socket on
//! Linux, TCP on localhost with a token on Windows (see `endpoint`), that
//! only this user can reach, where small commands ask for the status or
//! follow every change. Nothing here listens on the network.
//!
//! One request line, then answer lines:
//!
//! ```text
//! status       →  one status line, then the connection closes
//! follow       →  a status line now and one more after every change
//! go <name>    →  `ok: …` or `error: …` (focus to that PC)
//! home         →  `ok: …` (focus back to this PC)
//! switcher     →  `ok: …` or `error: …` (show the switcher window)
//! ```
//!
//! The orders only move the focus; nothing on this socket can send input.
//!
//! A status line is tab-separated: the focused PC (0 is this PC), `here`
//! or `elsewhere` (whether this PC is the one controlled now), then one
//! `online:<name>` or `offline:<name>` per peer.

pub mod mcp;

use crate::threads::LockAnyway;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A follower that stops reading is dropped instead of slowing the source.
const WRITE_TIMEOUT: Duration = Duration::from_millis(200);
/// A client that connects and says nothing is dropped too.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// The longest line a client may send: the token, or a request.
const MAX_LINE: usize = 512;
/// The whole request, token included, must arrive within this.
const REQUEST_TIME: Duration = Duration::from_secs(2);
/// How long a command waits for the source's main loop to answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
/// How long `record` waits for keys before giving up.
pub const RECORD_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Order {
    Go(String),
    Home,
    Switcher,
    /// Not a move: the answer is `mickey_config::peers::Peers` as text.
    Peers,
    /// Not a move: the PCs found on the network, one per line.
    Discover,
    /// Not a move: the clipboard history, one entry per line.
    History,
    /// Put this history entry back in the clipboard.
    HistoryCopy(u64),
    /// End Mickey cleanly: devices released, tray icon removed.
    Quit,
    /// The owner placed PCs: use config.toml's positions and tell the peers.
    Arranged,
    /// Name the next keys pressed together, or a key tapped twice.
    Record,
    /// Let a new PC ask to pair with this one, for a short while (#181).
    Pairing,
    /// Stop trusting the PC with this fingerprint (`mickey forget`, when
    /// only the running Mickey may change the list).
    Forget(String),
    /// Add the PC at this address, found on the network, and pair with it.
    Connect {
        address: std::net::SocketAddr,
        name: String,
    },
}

/// An order for the source's main loop, and where to send its one-line
/// answer (`ok: …` or `error: …`).
pub struct Request {
    pub order: Order,
    pub reply: Sender<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// `None`: this PC's keyboard and mouse are on this PC.
    pub focus: Option<usize>,
    /// Whether the keyboard and mouse in use control this PC now: this
    /// PC's own, or a peer's that came over. The last change wins (PRD
    /// 0009).
    pub here: bool,
    pub peers: Vec<(String, bool)>,
    /// A newer Mickey to update to (PRD 0013). Not in the status line,
    /// which bars such as Waybar read: asked for with `update`.
    pub update: Option<String>,
}

impl Status {
    pub fn to_line(&self) -> String {
        let mut line = self.focus.map_or(0, |peer| peer + 1).to_string();
        line.push_str(if self.here { "\there" } else { "\telsewhere" });
        for (name, online) in &self.peers {
            line.push('\t');
            line.push_str(if *online { "online:" } else { "offline:" });
            line.push_str(name);
        }
        line
    }

    pub fn from_line(line: &str) -> Option<Status> {
        let mut fields = line.trim_end_matches('\n').split('\t');
        let focus = match fields.next()?.parse::<usize>().ok()? {
            0 => None,
            card => Some(card - 1),
        };
        let here = match fields.next()? {
            "here" => true,
            "elsewhere" => false,
            _ => return None,
        };
        let peers = fields
            .map(|field| match field.split_once(':')? {
                ("online", name) => Some((name.to_string(), true)),
                ("offline", name) => Some((name.to_string(), false)),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        if focus.is_some_and(|peer| peer >= peers.len()) {
            return None;
        }
        Some(Status {
            focus,
            here,
            peers,
            update: None,
        })
    }

    /// For people: `mickey status`.
    pub fn describe(&self) -> String {
        let focus = match self.focus {
            None => mickey_config::i18n::t("status.this_pc"),
            Some(peer) => &self.peers[peer].0,
        };
        let mut text = format!(
            "{}: {focus}\n",
            mickey_config::i18n::t("status.focus_label")
        );
        let control = if self.here {
            mickey_config::i18n::t("status.this_pc")
        } else {
            mickey_config::i18n::t("status.another_pc")
        };
        text.push_str(&format!(
            "{}: {control}\n",
            mickey_config::i18n::t("status.in_control_label")
        ));
        for (name, online) in &self.peers {
            let state = if *online {
                mickey_config::i18n::t("status.online")
            } else {
                mickey_config::i18n::t("status.offline")
            };
            text.push_str(&format!("{name}: {state}\n"));
        }
        text
    }
}

/// One line for a Waybar `custom` module with `"return-type": "json"`. The
/// `class` lets the bar's CSS color it: `local`, `remote`, or `off` when no
/// source is running (`status` is `None`).
pub fn waybar_line(status: Option<&Status>) -> String {
    let Some(status) = status else {
        return format!(
            r#"{{"text":"{}","tooltip":"{}","class":"off","away":false}}"#,
            json_escape(mickey_config::i18n::t("waybar.off_text")),
            json_escape(mickey_config::i18n::t("waybar.off_tooltip")),
        );
    };
    let online = status.peers.iter().filter(|(_, online)| *online).count();
    let (focus, class) = match status.focus {
        None => (mickey_config::i18n::t("waybar.this_pc"), "local"),
        Some(peer) => (status.peers[peer].0.as_str(), "remote"),
    };
    let text = format!("{focus} · {online}/{}", status.peers.len());
    let tooltip = status.describe();
    let away = !status.here;
    format!(
        r#"{{"text":"{}","tooltip":"{}","class":"{class}","away":{away}}}"#,
        json_escape(&text),
        json_escape(tooltip.trim_end())
    )
}

/// Escapes a string for the inside of a JSON string literal.
fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

/// Where the control channel lives and how to reach it. Unix: a socket in
/// the user's runtime directory (0700). Windows, which has no Unix sockets
/// in std: TCP on 127.0.0.1 with a random port and a random token, both in
/// a file in the user's own %LOCALAPPDATA% that a client must read first.
#[cfg(unix)]
mod endpoint {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    pub type Stream = UnixStream;

    pub struct Endpoint {
        path: PathBuf,
    }

    pub struct Listener(UnixListener);

    impl Endpoint {
        /// `$XDG_RUNTIME_DIR/mickey/control.sock` on Linux, falling back to
        /// `$TMPDIR/mickey/control.sock` on macOS where `XDG_RUNTIME_DIR` is
        /// normally unset.
        pub fn default() -> Result<Endpoint, String> {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute());
            #[cfg(target_os = "macos")]
            let runtime = runtime.or_else(|| {
                std::env::var_os("TMPDIR")
                    .map(PathBuf::from)
                    .filter(|dir| dir.is_absolute())
                    .or_else(|| Some(std::env::temp_dir()))
            });
            let runtime =
                runtime.ok_or("XDG_RUNTIME_DIR is not set, so there is no control socket")?;
            Ok(Endpoint::at(runtime.join("mickey").join("control.sock")))
        }

        pub fn at(path: PathBuf) -> Endpoint {
            Endpoint { path }
        }

        pub fn connect(&self) -> io::Result<Stream> {
            UnixStream::connect(&self.path)
        }

        pub fn listen(&self) -> Result<Listener, String> {
            let dir = self.path.parent().expect("the socket path has a directory");
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
            if self.connect().is_ok() {
                return Err("another mickey source is already running".into());
            }
            // A socket file left by a crash answers nobody; replace it.
            let _ = fs::remove_file(&self.path);
            UnixListener::bind(&self.path)
                .map(Listener)
                .map_err(|err| format!("cannot listen on {}: {err}", self.path.display()))
        }
    }

    impl Listener {
        pub fn incoming(&self) -> impl Iterator<Item = Stream> + '_ {
            self.0.incoming().flatten()
        }

        /// The directory's permissions already keep other users out.
        pub fn admit(&self, _reader: &mut impl BufRead, _deadline: Instant) -> bool {
            true
        }
    }
}

#[cfg(windows)]
mod endpoint {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    pub type Stream = TcpStream;

    pub struct Endpoint {
        /// Holds "<port> <token>".
        file: PathBuf,
    }

    pub struct Listener {
        inner: TcpListener,
        token: String,
    }

    impl Endpoint {
        /// `%LOCALAPPDATA%\mickey\control.txt`.
        pub fn default() -> Result<Endpoint, String> {
            let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
            Ok(Endpoint::at(
                PathBuf::from(local).join("mickey").join("control.txt"),
            ))
        }

        pub fn at(file: PathBuf) -> Endpoint {
            Endpoint { file }
        }

        fn read(&self) -> io::Result<(u16, String)> {
            let text = fs::read_to_string(&self.file)?;
            let (port, token) = text
                .trim()
                .split_once(' ')
                .ok_or_else(|| io::Error::other("damaged control file"))?;
            let port = port.parse().map_err(io::Error::other)?;
            Ok((port, token.to_string()))
        }

        pub fn connect(&self) -> io::Result<Stream> {
            let (port, _) = self.read()?;
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
            introduce(&mut stream, self)?;
            Ok(stream)
        }

        pub fn listen(&self) -> Result<Listener, String> {
            if self.connect().is_ok() {
                // Any program of the user can write the file and listen
                // where it points, so Mickey would refuse to start (#349):
                // only a Mickey there counts. When Windows will not say
                // who listens, believe the file, as before.
                let port = self.read().map(|(port, _)| port).ok();
                let there = port.and_then(crate::platform::listener::program_on);
                let this = std::env::current_exe().ok();
                match there {
                    Some(there) if !same_program(&there, this.as_deref()) => eprintln!(
                        "mickey: {} pointed at {}, not Mickey; taking the control channel back",
                        self.file.display(),
                        there.display()
                    ),
                    _ => return Err("another mickey source is already running".into()),
                }
            }
            let inner = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .map_err(|err| format!("cannot listen on localhost: {err}"))?;
            let port = inner.local_addr().map_err(|err| err.to_string())?.port();
            let token = random_token()?;
            if let Some(dir) = self.file.parent() {
                fs::create_dir_all(dir).map_err(|err| err.to_string())?;
            }
            fs::write(&self.file, format!("{port} {token}"))
                .map_err(|err| format!("cannot write {}: {err}", self.file.display()))?;
            Ok(Listener { inner, token })
        }
    }

    impl Listener {
        pub fn incoming(&self) -> impl Iterator<Item = Stream> + '_ {
            self.inner.incoming().flatten()
        }

        /// Only a client that read the token from the user's own file may
        /// talk: other users, and web pages reaching localhost, cannot.
        pub fn admit(&self, reader: &mut impl BufRead, deadline: Instant) -> bool {
            read_line_by(reader, deadline).is_some_and(|line| line.trim() == self.token)
        }
    }

    /// Whether `there` is this same mickey.exe. Windows paths ignore case.
    fn same_program(there: &std::path::Path, this: Option<&std::path::Path>) -> bool {
        let canonical = |path: &std::path::Path| {
            fs::canonicalize(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .to_lowercase()
        };
        this.is_some_and(|this| canonical(there) == canonical(this))
    }

    /// Sends the token before the request.
    fn introduce(stream: &mut Stream, endpoint: &Endpoint) -> io::Result<()> {
        let (_, token) = endpoint.read()?;
        writeln!(stream, "{token}")
    }

    /// 32 random bytes as hex, from the same generator the identity keys
    /// use.
    fn random_token() -> Result<String, String> {
        Ok(crate::hex::encode(&crate::net::identity::random_bytes()?))
    }
}

use endpoint::{Endpoint, Stream};

/// Whether another `mickey source` answers on the control channel.
pub fn source_running() -> bool {
    Endpoint::default().is_ok_and(|endpoint| endpoint.connect().is_ok())
}

/// The source's end: publish a status whenever it changes.
pub struct Control {
    updates: Sender<Status>,
}

impl Control {
    /// Listens on the control channel. Fails if another `mickey source`
    /// already owns it.
    /// Orders arrive on `requests`, as any type that can be made from a
    /// `Request`, so the source can share one channel with its input.
    pub fn start<T: From<Request> + Send + 'static>(
        requests: Sender<T>,
    ) -> Result<Control, String> {
        Control::start_at(Endpoint::default()?, requests)
    }

    fn start_at<T: From<Request> + Send + 'static>(
        endpoint: Endpoint,
        requests: Sender<T>,
    ) -> Result<Control, String> {
        let listener = endpoint.listen()?;
        let latest = Arc::new(Mutex::new(None::<Status>));
        let (followers_in, followers) = mpsc::channel();
        let (updates, updates_out) = mpsc::channel();
        let shared = Arc::clone(&latest);
        crate::threads::spawn("control accept", move || {
            accept(listener, &shared, &followers_in, &requests)
        });
        crate::threads::spawn("control publish", move || {
            publish(updates_out, followers, &latest)
        });
        Ok(Control { updates })
    }

    pub fn publish(&self, status: Status) {
        // Only fails if the publisher thread is gone; then nobody listens.
        let _ = self.updates.send(status);
    }
}

/// One line, without its end, no longer than `MAX_LINE` and read before
/// `deadline`: `None` for a client that sends more, or sends it too slowly,
/// so one client never holds up the others (each read still waits at most
/// `READ_TIMEOUT`).
fn read_line_by(reader: &mut impl BufRead, deadline: Instant) -> Option<String> {
    let mut line = Vec::new();
    loop {
        if Instant::now() > deadline || line.len() > MAX_LINE {
            return None;
        }
        let chunk = reader.fill_buf().ok()?;
        if chunk.is_empty() {
            break;
        }
        if let Some(end) = chunk.iter().position(|&byte| byte == b'\n') {
            line.extend_from_slice(&chunk[..end]);
            reader.consume(end + 1);
            break;
        }
        let read = chunk.len();
        line.extend_from_slice(chunk);
        reader.consume(read);
    }
    (line.len() <= MAX_LINE).then_some(())?;
    String::from_utf8(line).ok()
}

fn accept<T: From<Request>>(
    listener: endpoint::Listener,
    latest: &Mutex<Option<Status>>,
    followers: &Sender<Stream>,
    requests: &Sender<T>,
) {
    for stream in listener.incoming() {
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
        // One reader for both lines, so nothing read ahead is lost.
        let mut reader = BufReader::new(&stream);
        let deadline = Instant::now() + REQUEST_TIME;
        if !listener.admit(&mut reader, deadline) {
            continue;
        }
        let Some(request) = read_line_by(&mut reader, deadline) else {
            continue;
        };
        drop(reader);
        let mut stream = stream;
        let status = latest.lock_anyway().clone();
        match request.trim() {
            "status" => {
                if let Some(status) = status {
                    let _ = writeln!(stream, "{}", status.to_line());
                }
            }
            "update" => {
                let waiting = status.and_then(|status| status.update);
                let _ = writeln!(stream, "{}", waiting.as_deref().unwrap_or("none"));
            }
            "follow" => {
                if let Some(status) = status {
                    let _ = writeln!(stream, "{}", status.to_line());
                }
                let _ = followers.send(stream);
            }
            other => {
                let order = match other.split_once(' ') {
                    _ if other == "home" => Some(Order::Home),
                    _ if other == "switcher" => Some(Order::Switcher),
                    _ if other == "peers" => Some(Order::Peers),
                    _ if other == "discover" => Some(Order::Discover),
                    _ if other == "history" => Some(Order::History),
                    _ if other == "quit" => Some(Order::Quit),
                    _ if other == "arranged" => Some(Order::Arranged),
                    _ if other == "record" => Some(Order::Record),
                    _ if other == "pairing" => Some(Order::Pairing),
                    Some(("history", id)) => id
                        .strip_prefix("copy ")
                        .and_then(|id| id.parse().ok())
                        .map(Order::HistoryCopy),
                    Some(("go", name)) => Some(Order::Go(name.to_string())),
                    Some(("forget", fingerprint)) => {
                        Some(Order::Forget(fingerprint.trim().to_string()))
                    }
                    Some(("connect", rest)) => rest.split_once(' ').and_then(|(address, name)| {
                        Some(Order::Connect {
                            address: address.parse().ok()?,
                            name: name.trim().to_string(),
                        })
                    }),
                    _ => None,
                };
                let answer = match order {
                    None => format!("error: unknown request `{other}`"),
                    Some(order) => {
                        // Recording waits for the owner to press the keys.
                        let wait = if order == Order::Record {
                            RECORD_TIMEOUT + ANSWER_TIMEOUT
                        } else {
                            ANSWER_TIMEOUT
                        };
                        let (reply, answer) = mpsc::channel();
                        let _ = requests.send(T::from(Request { order, reply }));
                        answer
                            .recv_timeout(wait)
                            .unwrap_or_else(|_| "error: mickey source did not answer".into())
                    }
                };
                let _ = writeln!(stream, "{answer}");
            }
        }
    }
}

fn publish(
    updates: Receiver<Status>,
    new_followers: Receiver<Stream>,
    latest: &Mutex<Option<Status>>,
) {
    let mut followers: Vec<Stream> = Vec::new();
    for status in updates {
        *latest.lock_anyway() = Some(status.clone());
        followers.extend(new_followers.try_iter());
        let line = format!("{}\n", status.to_line());
        followers.retain_mut(|stream| stream.write_all(line.as_bytes()).is_ok());
    }
}

/// The command's end: one request, the answer lines as they come.
pub fn request(request: &str) -> Result<impl Iterator<Item = io::Result<String>>, String> {
    request_at(&Endpoint::default()?, request)
}

fn request_at(
    endpoint: &Endpoint,
    request: &str,
) -> Result<impl Iterator<Item = io::Result<String>> + use<>, String> {
    let mut stream = endpoint
        .connect()
        .map_err(|_| "mickey source is not running (no control channel)".to_string())?;
    // Followers wait for changes for as long as they like.
    stream
        .set_read_timeout(None)
        .map_err(|err| err.to_string())?;
    writeln!(stream, "{request}").map_err(|err| err.to_string())?;
    Ok(BufReader::new(stream).lines())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_line_is_short_and_on_time_or_nothing() {
        let soon = Instant::now() + REQUEST_TIME;
        let mut two = io::Cursor::new(b"token\nstatus\n".to_vec());
        assert_eq!(read_line_by(&mut two, soon).as_deref(), Some("token"));
        assert_eq!(read_line_by(&mut two, soon).as_deref(), Some("status"));
        let long = vec![b'a'; MAX_LINE * 4];
        assert_eq!(read_line_by(&mut io::Cursor::new(long), soon), None);
        let late = Instant::now() - Duration::from_millis(1);
        assert_eq!(
            read_line_by(&mut io::Cursor::new(b"status\n".to_vec()), late),
            None
        );
    }

    fn status() -> Status {
        Status {
            focus: Some(1),
            here: false,
            peers: vec![("Windows A".into(), true), ("Win: B".into(), false)],
            update: None,
        }
    }

    #[test]
    fn a_status_line_round_trips() {
        let line = status().to_line();
        assert_eq!(line, "2\telsewhere\tonline:Windows A\toffline:Win: B");
        assert_eq!(Status::from_line(&line), Some(status()));
    }

    #[test]
    fn bad_lines_are_rejected() {
        assert_eq!(Status::from_line(""), None);
        assert_eq!(Status::from_line("x"), None);
        assert_eq!(
            Status::from_line("2\telsewhere\tonline:A"),
            None,
            "focus past the peers"
        );
        assert_eq!(Status::from_line("0\there\tmaybe:A"), None);
        assert_eq!(Status::from_line("0"), None, "no here or elsewhere");
        assert_eq!(
            Status::from_line("0\there"),
            Some(Status {
                focus: None,
                here: true,
                peers: vec![],
                update: None,
            })
        );
    }

    #[test]
    fn describe_is_for_people() {
        assert_eq!(
            status().describe(),
            "focus: Win: B\nin control: another PC\nWindows A: online\nWin: B: offline\n"
        );
    }

    #[test]
    fn waybar_lines_are_json_with_a_class() {
        assert_eq!(
            waybar_line(Some(&status())),
            r#"{"text":"Win: B · 1/2","tooltip":"focus: Win: B\nin control: another PC\nWindows A: online\nWin: B: offline","class":"remote","away":true}"#
        );
        let home = Status {
            focus: None,
            ..status()
        };
        let parked: serde_json::Value = serde_json::from_str(&waybar_line(Some(&home))).unwrap();
        assert_eq!(parked["class"], "local");
        assert_eq!(parked["away"], true);
        let active: serde_json::Value =
            serde_json::from_str(&waybar_line(Some(&Status { here: true, ..home }))).unwrap();
        assert_eq!(active["away"], false);
        assert!(waybar_line(None).contains(r#""class":"off""#));
    }

    #[test]
    fn json_escape_handles_quotes_backslashes_and_controls() {
        assert_eq!(json_escape("a\"b\\c\nd\u{1}"), r#"a\"b\\c\nd\u0001"#);
    }

    #[test]
    fn status_and_follow_over_a_real_socket() {
        let dir = std::env::temp_dir().join(format!("mickey-control-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("mickey").join("control");

        let (requests, orders) = mpsc::channel::<Request>();
        let control = Control::start_at(Endpoint::at(path.clone()), requests.clone()).unwrap();
        assert!(
            Control::start_at(Endpoint::at(path.clone()), requests).is_err(),
            "a second source is refused"
        );
        control.publish(status());
        std::thread::sleep(Duration::from_millis(50));

        let mut answer = request_at(&Endpoint::at(path.clone()), "status").unwrap();
        assert_eq!(answer.next().unwrap().unwrap(), status().to_line());
        assert!(answer.next().is_none(), "status closes after one line");

        let mut follow = request_at(&Endpoint::at(path.clone()), "follow").unwrap();
        assert_eq!(follow.next().unwrap().unwrap(), status().to_line());
        let home = Status {
            focus: None,
            ..status()
        };
        control.publish(home.clone());
        assert_eq!(follow.next().unwrap().unwrap(), home.to_line());

        let mut bad = request_at(&Endpoint::at(path.clone()), "dance").unwrap();
        assert!(bad.next().unwrap().unwrap().starts_with("error"));

        // An order reaches the main loop, and its answer reaches the client.
        let client = std::thread::spawn(move || {
            request_at(&Endpoint::at(path), "go Windows A")
                .unwrap()
                .next()
        });
        let order = orders.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(order.order, Order::Go("Windows A".into()));
        order.reply.send("ok: going".into()).unwrap();
        assert_eq!(client.join().unwrap().unwrap().unwrap(), "ok: going");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Another program listens where the control file points: Mickey
    /// starts anyway (#349).
    #[cfg(windows)]
    #[test]
    fn a_program_that_is_not_mickey_cannot_hold_the_control_channel() {
        use std::io::BufRead;
        let dir = std::env::temp_dir().join(format!("mickey-squat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("control.txt");
        let mut squatter = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "$l = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0); \
                 $l.Start(); $l.LocalEndpoint.Port; while ($true) { $l.AcceptTcpClient().Close() }",
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        std::io::BufReader::new(squatter.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        fs::write(&path, format!("{} {}", port.trim(), "f".repeat(64))).unwrap();
        let taken = Endpoint::at(path.clone()).listen();
        let _ = squatter.kill();
        let _ = squatter.wait();
        assert!(taken.is_ok(), "{:?}", taken.err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
