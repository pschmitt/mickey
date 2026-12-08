//! The secure link (PRD 0002): a Noise `XX` handshake, then every message
//! encrypted and authenticated.
//!
//! On the wire, each Noise message is framed by a 2-byte big-endian length:
//!
//! ```text
//! [len_hi] [len_lo] [noise message...]
//! ```
//!
//! Inside an encrypted message is one protocol frame body (type and
//! payload, without the old length byte).
//!
//! A data link (PRD 0011) carries bulk payloads instead: a message holding
//! the payload's length (4 bytes), then the payload in messages of up to
//! `BULK_CHUNK` bytes each.

use super::invalid;
use crate::net::identity::{Identity, NOISE_PARAMS};
use crate::net::protocol::{self, MAX_FRAME, Message};
use crate::threads::LockAnyway;
use snow::{HandshakeState, TransportState};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Noise adds a 16-byte authentication tag to every encrypted message.
const TAG_LEN: usize = 16;
/// The largest Noise message we accept. Handshake messages are under 100
/// bytes and transport messages at most `MAX_FRAME` plus the tag (244), so
/// anything bigger is hostile.
const MAX_NOISE_MESSAGE: usize = 256;
/// The largest bulk payload: a big screenshot fits, and a hostile peer
/// cannot make us hold gigabytes.
pub const MAX_BULK: usize = 64 << 20;
/// The most plaintext one Noise message carries (65 535 with its tag).
const BULK_CHUNK: usize = u16::MAX as usize - TAG_LEN;
/// A peer that stalls in the middle of the handshake is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// One end of an encrypted connection. Clones share the same cipher state,
/// so one thread can send while another receives. (A poisoned lock is used
/// anyway: if a panic left the state half-updated, the next message fails to
/// decrypt and the link closes, which is the safe outcome.)
pub struct Link {
    stream: TcpStream,
    noise: Arc<Mutex<TransportState>>,
    peer: [u8; 32],
    /// Six digits both sides compute alike (PRD 0010).
    code: u32,
}

impl Link {
    /// The concrete address used by this connection.
    pub fn peer_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.stream.peer_addr()
    }

    /// Runs the handshake as the side that connected (the source).
    pub fn initiate(stream: TcpStream, identity: &Identity) -> io::Result<Link> {
        let handshake = builder(identity)?.build_initiator().map_err(noise_error)?;
        // XX: -> e, <- e ee s es, -> s se
        Link::handshake(stream, handshake, &[true, false, true])
    }

    /// Runs the handshake as the side that listened (the target).
    pub fn respond(stream: TcpStream, identity: &Identity) -> io::Result<Link> {
        let handshake = builder(identity)?.build_responder().map_err(noise_error)?;
        Link::handshake(stream, handshake, &[false, true, false])
    }

    /// How long a `recv` may wait; `None` for ever.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    /// Whether the peer sends something within `wait`, without reading it:
    /// a wait that ends while a message is half read would leave the link
    /// out of step, a peek never does. The read timeout is left as it was.
    pub fn sends_within(&self, wait: Duration) -> io::Result<bool> {
        let before = self.stream.read_timeout()?;
        self.stream.set_read_timeout(Some(wait))?;
        let peeked = self.stream.peek(&mut [0u8; 1]);
        self.stream.set_read_timeout(before)?;
        match peeked {
            Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(_) => Ok(true),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    /// Whether the peer has closed the connection, seen at once and
    /// without reading anything: it only looks (a peek), so what the peer
    /// sent is still there to read. For a question shown while the peer
    /// waits, which is moot once it has gone (#420). Only while nothing
    /// else reads this link: it is made non-blocking for that look.
    ///
    /// Once the peer has sent something, a close behind it is not seen:
    /// the peek finds the data first. Who asks also needs a time limit.
    pub fn peer_gone(&self) -> bool {
        if self.stream.set_nonblocking(true).is_err() {
            return true;
        }
        // 0 bytes: the peer closed it. Data, or nothing yet: it is there.
        let gone = match self.stream.peek(&mut [0u8; 1]) {
            Ok(0) => true,
            Ok(_) => false,
            Err(err) => err.kind() != io::ErrorKind::WouldBlock,
        };
        self.stream.set_nonblocking(false).is_err() || gone
    }

    /// Closes the connection both ways, waking whoever is reading it.
    pub fn shutdown(&self) -> io::Result<()> {
        self.stream.shutdown(std::net::Shutdown::Both)
    }

    /// The other side's public key, proven by the handshake.
    pub fn peer_key(&self) -> &[u8; 32] {
        &self.peer
    }

    /// The other side's address, as the connection sees it.
    pub fn peer_ip(&self) -> io::Result<std::net::IpAddr> {
        self.stream.peer_addr().map(|addr| addr.ip())
    }

    /// The pairing code, e.g. "042 917": the same on both PCs only if no
    /// machine sits in between (PRD 0010).
    pub fn pairing_code(&self) -> String {
        format!("{:03} {:03}", self.code / 1000, self.code % 1000)
    }

    /// Another handle on the same link: the source reads pongs with one,
    /// the target sends a switcher pick back with one. They share the
    /// cipher state, so nonces stay in order.
    pub fn try_clone(&self) -> io::Result<Link> {
        Ok(Link {
            stream: self.stream.try_clone()?,
            noise: Arc::clone(&self.noise),
            peer: self.peer,
            code: self.code,
        })
    }

    pub fn send(&mut self, message: &Message) -> io::Result<()> {
        let mut frame = [0u8; MAX_FRAME];
        let len = protocol::encode(message, &mut frame);
        let mut sealed = [0u8; MAX_FRAME + TAG_LEN];
        // Hold the lock until the bytes are written: messages must reach the
        // wire in the order they were encrypted, or the peer's nonces break.
        let mut noise = self.noise.lock_anyway();
        let sealed_len = noise
            .write_message(&frame[1..len], &mut sealed)
            .map_err(noise_error)?;
        write_noise(&mut self.stream, &sealed[..sealed_len])
    }

    /// Reads one message. A frame that was changed, replayed, dropped or
    /// reordered fails to decrypt, which is an error.
    pub fn recv(&mut self) -> io::Result<Message> {
        let mut sealed = [0u8; MAX_NOISE_MESSAGE];
        let len = read_noise(&mut self.stream, &mut sealed)?;
        let mut body = [0u8; MAX_NOISE_MESSAGE];
        // Only the decryption holds the lock, never the blocking read.
        let body_len = self
            .noise
            .lock_anyway()
            .read_message(&sealed[..len], &mut body)
            .map_err(noise_error)?;
        protocol::decode(&body[..body_len]).map_err(|err| invalid(err.to_string()))
    }

    /// Sends `bytes` whole, on a data link (PRD 0011): never on the input
    /// link, where it would hold key presses behind it. Its length goes
    /// first, in a message of its own, then the bytes as a stream.
    pub fn send_bulk(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > MAX_BULK {
            return Err(invalid(format!(
                "{} bytes is more than a bulk payload may hold",
                bytes.len()
            )));
        }
        let length = (bytes.len() as u32).to_be_bytes();
        // One lock for both: another sender's message between the length
        // and the bytes would be read as part of the payload.
        let mut noise = self.noise.lock_anyway();
        let mut encrypt = |plain: &[u8], sealed: &mut [u8]| noise.write_message(plain, sealed);
        // Four bytes are always one message, as the reader expects.
        seal_stream(&mut self.stream, &length[..], 4, &mut encrypt)?;
        seal_stream(&mut self.stream, bytes, bytes.len() as u64, &mut encrypt)
    }

    /// Reads one payload sent with `send_bulk`.
    pub fn recv_bulk(&mut self) -> io::Result<Vec<u8>> {
        let mut sealed = vec![0u8; BULK_CHUNK + TAG_LEN];
        let mut plain = vec![0u8; BULK_CHUNK + TAG_LEN];
        let header = self.open(&mut sealed, &mut plain)?;
        let length: [u8; 4] = plain[..header]
            .try_into()
            .map_err(|_| invalid("a bulk payload must start with its length".into()))?;
        let length = u32::from_be_bytes(length) as usize;
        if length > MAX_BULK {
            return Err(invalid(format!(
                "the peer announced {length} bytes, too many"
            )));
        }
        // Grown as the data arrives, not reserved from the announced
        // length: a peer could announce 64 MiB on every link and send
        // nothing.
        let mut payload = Vec::with_capacity(length.min(1 << 20));
        self.recv_stream(&mut payload, length as u64)?;
        Ok(payload)
    }

    /// Sends exactly `length` bytes read from `source`, in Noise messages
    /// of up to 64 KB, so memory stays the same whatever the size (PRD
    /// 0015). The peer must already know `length`: it calls `recv_stream`
    /// with the same number. A `source` that ends early is an error.
    ///
    /// The lock is taken for each message, not the whole stream, so the
    /// peer's messages (a cancel, a "still here") still decrypt meanwhile.
    /// No other thread may send on this link until it returns.
    pub fn send_stream(&mut self, source: impl Read, length: u64) -> io::Result<()> {
        let noise = &self.noise;
        seal_stream(&mut self.stream, source, length, |plain, sealed| {
            noise.lock_anyway().write_message(plain, sealed)
        })
    }

    /// Writes exactly `length` bytes from the peer's `send_stream` into
    /// `sink`. A message that would go past `length` is an error: the
    /// peer never makes this side write more than it announced.
    pub fn recv_stream(&mut self, mut sink: impl Write, length: u64) -> io::Result<()> {
        let mut sealed = vec![0u8; BULK_CHUNK + TAG_LEN];
        let mut plain = vec![0u8; BULK_CHUNK + TAG_LEN];
        let mut left = length;
        while left > 0 {
            let got = self.open(&mut sealed, &mut plain)?;
            if got == 0 || got as u64 > left {
                return Err(invalid("a stream does not match its length".into()));
            }
            sink.write_all(&plain[..got])?;
            left -= got as u64;
        }
        Ok(())
    }

    /// Reads and decrypts one message into `plain`; returns its length.
    /// Only the decryption holds the lock, never the blocking read.
    fn open(&mut self, sealed: &mut [u8], plain: &mut [u8]) -> io::Result<usize> {
        let len = read_noise(&mut self.stream, sealed)?;
        self.noise
            .lock_anyway()
            .read_message(&sealed[..len], plain)
            .map_err(noise_error)
    }

    /// `writes[i]` says whether this side sends handshake message `i`.
    fn handshake(
        mut stream: TcpStream,
        mut handshake: HandshakeState,
        writes: &[bool],
    ) -> io::Result<Link> {
        // The whole handshake, not each read: a peer trickling one byte
        // just under a per-read timeout would hold the link for minutes.
        let until = Instant::now() + HANDSHAKE_TIMEOUT;
        let mut message = [0u8; MAX_NOISE_MESSAGE];
        let mut payload = [0u8; MAX_NOISE_MESSAGE];
        for &write in writes {
            if write {
                let len = handshake
                    .write_message(&[], &mut message)
                    .map_err(noise_error)?;
                write_noise(&mut stream, &message[..len])?;
            } else {
                let len = read_noise(
                    &mut Before {
                        stream: &stream,
                        until,
                    },
                    &mut message,
                )?;
                let carried = handshake
                    .read_message(&message[..len], &mut payload)
                    .map_err(noise_error)?;
                // Mickey sends nothing in the handshake's messages: what
                // a peer puts there could only be a lever on the pairing
                // code (it changes the handshake hash).
                if carried != 0 {
                    return Err(invalid("the peer sent data inside the handshake".into()));
                }
            }
        }
        stream.set_read_timeout(None)?;
        let peer = handshake
            .get_remote_static()
            .and_then(|key| <[u8; 32]>::try_from(key).ok())
            .ok_or_else(|| invalid("peer sent no identity".into()))?;
        let hash = handshake.get_handshake_hash().to_vec();
        let mut noise = handshake.into_transport_mode().map_err(noise_error)?;
        let initiator = writes.first() == Some(&true);
        let code = agree_code(&mut stream, &mut noise, initiator, &hash, until)?;
        stream.set_read_timeout(None)?;
        Ok(Link {
            stream,
            noise: Arc::new(Mutex::new(noise)),
            peer,
            code,
        })
    }
}

/// Six digits from the handshake hash. Both sides end the handshake with
/// the same hash, which covers both public keys and both ephemeral keys:
/// a machine in the middle runs two handshakes with different keys, so the
/// two PCs would show different codes. The leftover bias of `% 1_000_000`
/// on 32 bits is under 0.03 %, too little to help an attacker guess.
fn code_from(hash: &[u8]) -> u32 {
    let first = hash.first_chunk::<4>().copied().unwrap_or_default();
    u32::from_be_bytes(first) % 1_000_000
}

/// The six-digit code both screens show, agreed so that a machine in the
/// middle cannot choose it (found in the security review after 0.3.0).
///
/// From the handshake hash alone, a machine in the middle runs two
/// handshakes, one with each PC, and can try a million variations of its
/// side of one of them, in about a second, until both hashes give the
/// same six digits. So each side adds 32 random bytes, and the side that
/// connected commits to its own before it sees the other's:
///
/// ```text
/// initiator -> BLAKE2s(n_i)     a commitment: n_i is fixed, still secret
/// initiator <- n_r
/// initiator -> n_i              checked against the commitment
/// code = BLAKE2s(handshake hash, n_i, n_r)
/// ```
///
/// Whatever a machine in the middle does, the last value on each side is
/// chosen by an honest PC after it can no longer change its own, so the
/// two codes match by chance: one in a million per attempt. The messages
/// travel encrypted, over the session just made.
fn agree_code(
    stream: &mut TcpStream,
    noise: &mut TransportState,
    initiator: bool,
    hash: &[u8],
    until: Instant,
) -> io::Result<u32> {
    use snow::resolvers::{CryptoResolver, DefaultResolver};
    let resolver = DefaultResolver;
    let blake2s = |parts: &[&[u8]]| -> io::Result<[u8; 32]> {
        let mut hasher = resolver
            .resolve_hash(&snow::params::HashChoice::Blake2s)
            .ok_or_else(|| invalid("BLAKE2s is missing".into()))?;
        for part in parts {
            hasher.input(part);
        }
        let mut out = [0u8; 32];
        hasher.result(&mut out);
        Ok(out)
    };
    let mut mine = [0u8; 32];
    resolver
        .resolve_rng()
        .ok_or_else(|| invalid("no random source".into()))?
        .try_fill_bytes(&mut mine)
        .map_err(noise_error)?;
    let theirs = if initiator {
        send_32(stream, noise, &blake2s(&[&mine])?)?;
        let theirs = receive_32(stream, noise, until)?;
        send_32(stream, noise, &mine)?;
        theirs
    } else {
        let commitment = receive_32(stream, noise, until)?;
        send_32(stream, noise, &mine)?;
        let theirs = receive_32(stream, noise, until)?;
        if blake2s(&[&theirs])? != commitment {
            return Err(invalid(
                "the pairing code's commitment did not match".into(),
            ));
        }
        theirs
    };
    let (first, second) = if initiator {
        (&mine, &theirs)
    } else {
        (&theirs, &mine)
    };
    Ok(code_from(&blake2s(&[hash, first, second])?))
}

/// Sends one 32-byte value over the new session.
fn send_32(stream: &mut TcpStream, noise: &mut TransportState, bytes: &[u8; 32]) -> io::Result<()> {
    let mut sealed = [0u8; 32 + TAG_LEN];
    let len = noise
        .write_message(bytes, &mut sealed)
        .map_err(noise_error)?;
    write_noise(stream, &sealed[..len])
}

/// One 32-byte value the peer sent over the new session, before `until`.
/// Anything else is a Mickey from before the pairing commitment.
fn receive_32(
    stream: &mut TcpStream,
    noise: &mut TransportState,
    until: Instant,
) -> io::Result<[u8; 32]> {
    let mut sealed = [0u8; MAX_NOISE_MESSAGE];
    let len = read_noise(
        &mut Before {
            stream: &*stream,
            until,
        },
        &mut sealed,
    )?;
    let mut plain = [0u8; MAX_NOISE_MESSAGE];
    let got = noise
        .read_message(&sealed[..len], &mut plain)
        .map_err(noise_error)?;
    plain[..got]
        .try_into()
        .map_err(|_| invalid("the other PC runs an older Mickey: update both".into()))
}

fn builder(identity: &Identity) -> io::Result<snow::Builder<'_>> {
    let params = NOISE_PARAMS.parse().map_err(noise_error)?;
    snow::Builder::new(params)
        .local_private_key(identity.private())
        .map_err(noise_error)
}

/// Sends exactly `length` bytes of `source`, each piece encrypted by
/// `encrypt` (which says how the lock is held) and written in order.
fn seal_stream(
    stream: &mut TcpStream,
    mut source: impl Read,
    length: u64,
    mut encrypt: impl FnMut(&[u8], &mut [u8]) -> Result<usize, snow::Error>,
) -> io::Result<()> {
    let mut plain = vec![0u8; BULK_CHUNK];
    let mut sealed = vec![0u8; BULK_CHUNK + TAG_LEN];
    let mut left = length;
    while left > 0 {
        let piece = &mut plain[..left.min(BULK_CHUNK as u64) as usize];
        source.read_exact(piece)?;
        let len = encrypt(piece, &mut sealed).map_err(noise_error)?;
        write_noise(stream, &sealed[..len])?;
        left -= piece.len() as u64;
    }
    Ok(())
}

/// Messages up to this size (every input event) go out as one write.
const ONE_WRITE: usize = 1024;

fn write_noise(stream: &mut impl Write, message: &[u8]) -> io::Result<()> {
    // At most 65 535 bytes (a bulk chunk with its tag): fits in two bytes.
    let len = (message.len() as u16).to_be_bytes();
    if message.len() <= ONE_WRITE {
        // Length and message in one write: with TCP_NODELAY two writes are
        // two packets, and the peer wakes twice per key press.
        let mut framed = [0u8; 2 + ONE_WRITE];
        framed[..2].copy_from_slice(&len);
        framed[2..2 + message.len()].copy_from_slice(message);
        return stream.write_all(&framed[..2 + message.len()]);
    }
    stream.write_all(&len)?;
    stream.write_all(message)
}

/// Reads `stream` until `until`, however slowly the bytes come: each read
/// waits only for the time left.
struct Before<'a> {
    stream: &'a TcpStream,
    until: Instant,
}

impl Read for Before<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the handshake took too long",
            ));
        }
        self.stream.set_read_timeout(Some(left))?;
        (&mut &*self.stream).read(buf)
    }
}

/// Reads one Noise message into `buf`; longer than `buf` is an error, so
/// the input link keeps refusing anything over `MAX_NOISE_MESSAGE`.
fn read_noise(stream: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut len = [0u8; 2];
    stream.read_exact(&mut len)?;
    let len = usize::from(u16::from_be_bytes(len));
    if len == 0 || len > buf.len() {
        return Err(invalid(format!(
            "noise message length {len} is out of range"
        )));
    }
    stream.read_exact(&mut buf[..len])?;
    Ok(len)
}

/// snow's errors carry no key material, only what went wrong.
fn noise_error(err: impl std::fmt::Display) -> io::Error {
    invalid(format!("secure link: {err}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_handshake_trickled_byte_by_byte_still_ends_in_time() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        // Says a 200-byte message is coming, then sends a byte a second:
        // each read is quick, the whole would take minutes.
        std::thread::spawn(move || {
            let mut stream = TcpStream::connect(address).unwrap();
            let _ = stream.write_all(&200u16.to_be_bytes());
            for _ in 0..200 {
                if stream.write_all(&[0]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let identity = crate::net::identity::Identity::generate().unwrap();
        let started = Instant::now();
        assert!(Link::respond(stream, &identity).is_err());
        let took = started.elapsed();
        assert!(
            took < HANDSHAKE_TIMEOUT + Duration::from_secs(2),
            "{took:?}"
        );
    }

    #[test]
    fn an_input_message_is_one_write_and_reads_back() {
        /// Counts `write` calls, as the socket would see them.
        struct Counting(Vec<u8>, usize);
        impl Write for Counting {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.1 += 1;
                self.0.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut out = Counting(Vec::new(), 0);
        write_noise(&mut out, &[7; 27]).unwrap();
        assert_eq!(out.1, 1, "was 2 before: length, then message");
        assert_eq!(&out.0[..2], &27u16.to_be_bytes());
        let mut big = Counting(Vec::new(), 0);
        write_noise(&mut big, &vec![1; 4000]).unwrap();
        assert_eq!(big.0.len(), 4002);
    }

    use super::*;
    use crate::input::event::InputEvent;
    use std::net::{SocketAddr, TcpListener};
    use std::thread;

    const KEY: Message = Message::Input(InputEvent::Key {
        code: 30,
        pressed: true,
    });

    fn listener() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a free localhost port");
        let addr = listener
            .local_addr()
            .expect("a bound listener has an address");
        (listener, addr)
    }

    /// A target thread that answers the handshake and collects messages
    /// until the link fails or closes.
    fn target(identity: Identity) -> (SocketAddr, thread::JoinHandle<(Vec<Message>, io::Error)>) {
        let (listener, addr) = listener();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("the test connects");
            let mut link = Link::respond(stream, &identity).expect("handshake");
            let mut got = Vec::new();
            loop {
                match link.recv() {
                    Ok(message) => got.push(message),
                    Err(err) => return (got, err),
                }
            }
        });
        (addr, handle)
    }

    /// Relays source → target frame by frame, letting `mangle` change the
    /// frames after the handshake (index 0 and 1 are handshake messages).
    fn proxy(target: SocketAddr, mangle: fn(usize, Vec<u8>) -> Vec<Vec<u8>>) -> SocketAddr {
        let (listener, addr) = listener();
        thread::spawn(move || {
            let (mut source, _) = listener.accept().expect("the test connects");
            let mut target = TcpStream::connect(target).expect("target is listening");
            let (mut back_from, mut back_to) =
                (target.try_clone().unwrap(), source.try_clone().unwrap());
            thread::spawn(move || io::copy(&mut back_from, &mut back_to));
            let mut buf = [0u8; MAX_NOISE_MESSAGE];
            for index in 0.. {
                let Ok(len) = read_noise(&mut source, &mut buf) else {
                    return;
                };
                for frame in mangle(index, buf[..len].to_vec()) {
                    if write_noise(&mut target, &frame).is_err() {
                        return;
                    }
                }
            }
        });
        addr
    }

    #[test]
    fn both_sides_learn_each_others_key_and_messages_cross() {
        let (source_id, target_id) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let target_key = *target_id.public();
        let (addr, handle) = target(target_id);
        let mut link = Link::initiate(TcpStream::connect(addr).unwrap(), &source_id).unwrap();
        assert_eq!(link.peer_key(), &target_key);
        link.send(&KEY).unwrap();
        link.send(&Message::Ping { id: 9 }).unwrap();
        drop(link);
        let (got, err) = handle.join().unwrap();
        assert_eq!(got, [KEY, Message::Ping { id: 9 }]);
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn both_sides_show_the_same_code_and_each_connection_a_new_one() {
        let (listener, addr) = listener();
        let target = thread::spawn(move || {
            let identity = Identity::generate().unwrap();
            (0..2)
                .map(|_| {
                    let (stream, _) = listener.accept().unwrap();
                    Link::respond(stream, &identity).unwrap().pairing_code()
                })
                .collect::<Vec<_>>()
        });
        let source = Identity::generate().unwrap();
        let first = Link::initiate(TcpStream::connect(addr).unwrap(), &source).unwrap();
        let second = Link::initiate(TcpStream::connect(addr).unwrap(), &source).unwrap();
        let theirs = target.join().unwrap();
        assert_eq!(first.pairing_code(), theirs[0]);
        assert_eq!(second.pairing_code(), theirs[1]);
        assert_ne!(theirs[0], theirs[1], "fresh ephemeral keys, fresh code");
        assert!(first.pairing_code().len() == 7 && first.pairing_code().as_bytes()[3] == b' ');
    }

    #[test]
    fn a_changed_byte_closes_the_link() {
        let (addr, handle) = target(Identity::generate().unwrap());
        let flip = |index, mut frame: Vec<u8>| {
            // 0, 1: the handshake; 2, 3: the code's commitment and
            // reveal; 4 on: messages. The second message is changed.
            if index == 5 {
                frame[0] ^= 1;
            }
            vec![frame]
        };
        let addr = proxy(addr, flip);
        let mut link = Link::initiate(
            TcpStream::connect(addr).unwrap(),
            &Identity::generate().unwrap(),
        )
        .unwrap();
        for _ in 0..3 {
            link.send(&KEY).unwrap();
        }
        let (got, err) = handle.join().unwrap();
        assert_eq!(got, [KEY], "only the message before the changed one");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_changed_reveal_is_refused() {
        // The initiator's reveal (frame 3) arrives changed: the PC that
        // listens refuses the link before any message or code.
        let (listener, addr) = listener();
        let responder = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            Link::respond(stream, &Identity::generate().unwrap()).err()
        });
        let flip = |index, mut frame: Vec<u8>| {
            if index == 3 {
                frame[0] ^= 1;
            }
            vec![frame]
        };
        let addr = proxy(addr, flip);
        let _ = Link::initiate(
            TcpStream::connect(addr).unwrap(),
            &Identity::generate().unwrap(),
        );
        let refused = responder.join().unwrap().expect("the link is refused");
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_replayed_frame_closes_the_link() {
        let (addr, handle) = target(Identity::generate().unwrap());
        let replay = |index, frame: Vec<u8>| {
            // The first message (see a_changed_byte_closes_the_link).
            if index == 4 {
                vec![frame.clone(), frame]
            } else {
                vec![frame]
            }
        };
        let addr = proxy(addr, replay);
        let mut link = Link::initiate(
            TcpStream::connect(addr).unwrap(),
            &Identity::generate().unwrap(),
        )
        .unwrap();
        link.send(&KEY).unwrap();
        let (got, err) = handle.join().unwrap();
        assert_eq!(got, [KEY]);
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_link_says_when_its_peer_closes_it_and_reads_nothing() {
        use std::time::Duration;
        let (mut ours, mut theirs) = crate::test_util::link_pair();
        assert!(!ours.peer_gone(), "nothing sent yet is no close");
        theirs.send_bulk(b"still here").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!ours.peer_gone(), "data is no close");
        assert_eq!(ours.recv_bulk().unwrap(), b"still here", "the peek kept it");
        drop(theirs);
        std::thread::sleep(Duration::from_millis(200));
        assert!(ours.peer_gone());
        // And the link reads as before: blocking, so a closed one ends.
        assert!(ours.recv_bulk().is_err());
    }
}
