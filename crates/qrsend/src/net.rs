//! A direct TCP connection between a sending and a receiving `qrsend` on the
//! same network (docs/PROTOCOL.md §12.2).
//!
//! The sender listens and says where in a link code mixed into its stream,
//! together with a key. A receiver that reads the code connects; from then on
//! the transfer also travels through the connection, far faster than through
//! a camera. The codes on the screen keep going, and are all there is if the
//! connection never comes up or breaks.
//!
//! Everything on the connection is encrypted with keys derived from the key
//! in the code, so only someone who saw the sender's screen can take part,
//! and nobody else on the network can read or alter it.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use qrsend_core::direct::{self, DirectSender};
use qrsend_core::feedback::{self, Feedback};
use qrsend_core::link::TcpOffer;
use qrsend_core::sender::{SegmentSource, SessionLayout};

use crate::log;

const MAGIC: &[u8; 7] = b"QSTCP1\n";
/// The receiver's first line: it is who it should be (it knows the key).
const HELLO: &str = "B1";
/// Symbol size of the frames sent through the connection.
pub const SYMBOL_SIZE: usize = 4096;
/// Plain bytes per record, about.
const MESSAGE_BYTES: usize = 256 << 10;
/// No record is larger than this (a damaged length must not allocate at will).
const MAX_RECORD: usize = 4 << 20;
/// The greeting is the one record before the other side has shown that it
/// knows the key: it is small.
const MAX_GREETING: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// The whole handshake, however the other side spreads its bytes out.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Handshakes under way at once, at most (each takes a thread).
const MAX_HANDSHAKES: usize = 16;
/// How often the receiver reports, at most.
pub const REPLY_EVERY: Duration = Duration::from_millis(100);
/// Everything was sent, something is still missing, and no report settles
/// it: after this long, more is sent regardless.
const IDLE: Duration = Duration::from_secs(3);

/// One direction of the connection: records sealed with a key of its own,
/// numbered so that none can be replayed, dropped or reordered unnoticed.
struct Seal {
    cipher: ChaCha20Poly1305,
    counter: u64,
}

impl Seal {
    fn new(key: [u8; 32]) -> Self {
        Seal {
            cipher: ChaCha20Poly1305::new(&key.into()),
            counter: 0,
        }
    }

    fn nonce(&mut self) -> Nonce {
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&self.counter.to_le_bytes());
        self.counter += 1;
        nonce.into()
    }

    fn write(&mut self, to: &mut impl Write, plain: &[u8]) -> Result<()> {
        let nonce = self.nonce();
        let sealed = self
            .cipher
            .encrypt(&nonce, plain)
            .map_err(|_| anyhow::anyhow!("cannot encrypt"))?;
        to.write_all(&(sealed.len() as u32).to_le_bytes())?;
        to.write_all(&sealed)?;
        Ok(())
    }

    /// `None` when the other side closed the connection. Records longer than
    /// `max` are refused before anything is allocated for them.
    fn read(&mut self, from: &mut impl Read, max: usize) -> Result<Option<Vec<u8>>> {
        match sealed_record(from, max)? {
            Some(sealed) => self.open(&sealed).map(Some),
            None => Ok(None),
        }
    }

    /// Opens the next record of the connection.
    fn open(&mut self, sealed: &[u8]) -> Result<Vec<u8>> {
        let nonce = self.nonce();
        self.cipher
            .decrypt(&nonce, sealed)
            .map_err(|_| anyhow::anyhow!("the other side does not have the key from the code"))
    }
}

/// The next record as it is on the connection, still sealed.
fn sealed_record(from: &mut impl Read, max: usize) -> Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match from.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > max {
        bail!("the connection carries something else than a QRSend transfer");
    }
    let mut sealed = vec![0u8; len];
    from.read_exact(&mut sealed)?;
    Ok(Some(sealed))
}

/// Reads from a connection with one time limit for everything read through
/// it: a timeout for each read alone lets a peer that sends a byte now and
/// then hold on for as long as it likes.
struct Deadline<'a> {
    stream: &'a TcpStream,
    until: Instant,
}

impl<'a> Deadline<'a> {
    fn new(stream: &'a TcpStream, within: Duration) -> Self {
        Deadline {
            stream,
            until: Instant::now() + within,
        }
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "handshake took too long",
            ));
        }
        self.stream.set_read_timeout(Some(left))?;
        let mut stream = self.stream;
        stream.read(buf)
    }
}

/// Keys for the two directions, from the key in the code and what each side
/// contributed to this connection (so no two connections share keys).
///
/// `key`: 32 bytes from a current offer, or the 16 that versions before
/// 0.1.11 know (of their own offers, or the first half of a current one).
/// The two never give the same keys, whatever the bytes.
fn seals(key: &[u8], from_receiver: &[u8; 16], from_sender: &[u8; 16]) -> (Seal, Seal) {
    let mut material = key.to_vec();
    material.extend_from_slice(from_receiver);
    material.extend_from_slice(from_sender);
    let derive = |context| Seal::new(blake3::derive_key(context, &material));
    match key.len() {
        16 => (
            derive("qrsend 0.1.3 tcp: sender to receiver"),
            derive("qrsend 0.1.3 tcp: receiver to sender"),
        ),
        _ => (
            derive("qrsend 0.1.11 tcp, 256-bit key: sender to receiver"),
            derive("qrsend 0.1.11 tcp, 256-bit key: receiver to sender"),
        ),
    }
}

/// Said once, on the terminal and in the log, by the side that notices: the
/// other side is a version that knows the shorter key only.
fn warn_short_key(who: &str) {
    log::line("link", || {
        "TCP: 128-bit key (the other side is an older version)".into()
    });
    eprintln!(
        "WARNING: {who} is an older version of qrsend: this network connection is keyed with \
         128 bits instead of 256. (What is encrypted for a device stays encrypted as it is.)"
    );
}

// ------------------------------------------------------------------ sender

/// What the connection tells the part of the sender that shows the codes.
pub enum LinkEvent {
    Up,
    Down,
    Feedback(Feedback),
    /// The codes of an offer that replaces the one before it (a WebRTC
    /// offer makes one connection, see `crate::rtc`).
    #[cfg_attr(not(feature = "webrtc"), allow(dead_code))]
    Offer(Vec<String>),
}

/// The kind of an address, which says over what a connection runs (and is
/// all the log records of it). The same kinds as the web app's.
pub(crate) fn address_kind(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(a) => {
            let [x, y, ..] = a.octets();
            if a.is_loopback() {
                "v4 loopback"
            } else if a.is_private() {
                "v4 private"
            } else if a.is_link_local() {
                "v4 link-local"
            } else if x == 100 && (64..128).contains(&y) {
                "v4 carrier"
            } else if x == 192 && y == 0 {
                "v4 transition"
            } else {
                "v4 public"
            }
        }
        IpAddr::V6(a) => match a.segments()[0] {
            _ if a.is_loopback() => "v6 loopback",
            s if s & 0xffc0 == 0xfe80 => "v6 link-local",
            s if s & 0xfe00 == 0xfc00 => "v6 private",
            s if s & 0xe000 == 0x2000 => "v6 global",
            _ => "v6 other",
        },
    }
}

/// Whether an address of that kind exists within one network only (see
/// the web app's `addresses.ts`).
pub(crate) fn within_one_network(ip: IpAddr) -> bool {
    matches!(
        address_kind(ip),
        "v4 loopback"
            | "v4 private"
            | "v4 link-local"
            | "v6 loopback"
            | "v6 link-local"
            | "v6 private"
    )
}

/// Over what a connection between two addresses runs: one network
/// ("local") or the internet, as far as the addresses say.
pub(crate) fn path_between(own: IpAddr, other: IpAddr) -> &'static str {
    if within_one_network(own) || within_one_network(other) {
        return "local";
    }
    match (own, other) {
        // Devices on one network share the first 64 bits.
        (IpAddr::V6(a), IpAddr::V6(b)) if a.segments()[..4] == b.segments()[..4] => "local",
        _ => "internet",
    }
}

/// For the log: the kinds of the two ends of a connection, and over what
/// it runs.
pub(crate) fn path_said(own: SocketAddr, other: SocketAddr) -> String {
    format!(
        "own=\"{}\" other=\"{}\" over={}",
        address_kind(own.ip()),
        address_kind(other.ip()),
        path_between(own.ip(), other.ip())
    )
}

/// Addresses of this machine other devices on the network may reach. Asking
/// the system which address it would use toward a few places finds them
/// without sending anything.
pub(crate) fn local_addresses() -> Vec<IpAddr> {
    let mut found = Vec::new();
    for target in [
        "192.168.255.254:9",
        "10.255.255.254:9",
        "172.31.255.254:9",
        "8.8.8.8:9",
    ] {
        let target: SocketAddr = target.parse().unwrap();
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if socket.connect(target).is_err() {
            continue;
        }
        if let Ok(local) = socket.local_addr() {
            let ip = local.ip();
            if !ip.is_unspecified() && !ip.is_loopback() && !found.contains(&ip) {
                found.push(ip);
            }
        }
    }
    found
}

/// Starts listening. `address`: what to announce instead of the addresses
/// found (for a machine with several networks); `port` 0 lets the system
/// choose.
pub fn listen(address: Option<&str>, port: u16) -> Result<(TcpListener, TcpOffer)> {
    // IPv4 unless an IPv6 address is asked for: one socket for both is not
    // something every system does.
    let v6 = address.is_some_and(|a| a.parse::<std::net::Ipv6Addr>().is_ok());
    let listener = TcpListener::bind((if v6 { "::" } else { "0.0.0.0" }, port))
        .context("cannot listen for a network connection")?;
    let addresses: Vec<String> = match address {
        Some(a) => vec![a.to_string()],
        None => local_addresses().iter().map(IpAddr::to_string).collect(),
    };
    if addresses.is_empty() {
        bail!("this machine has no network address to offer (give one with --lan-address)");
    }
    let offer = TcpOffer {
        port: listener.local_addr()?.port(),
        key: rand::random(),
        addresses: addresses.into_iter().take(4).collect(),
        more: Some(rand::random()),
    };
    Ok((listener, offer))
}

struct Outgoing<S> {
    direct: DirectSender<S>,
    /// Records written so far.
    sent: u64,
    /// Records the receiver has taken in.
    taken: u64,
    done: bool,
    failed: bool,
}

/// Serves receivers that connect, one at a time, until one reports that it
/// has everything. `source` opens the transfer's data anew (each connection
/// reads on its own).
///
/// Every connection first goes through the handshake on a thread of its own,
/// within a time limit: whoever connects without the key (anyone on the
/// network can) is turned away without holding up a receiver that has it.
pub fn serve<S, F>(
    listener: TcpListener,
    offer: TcpOffer,
    layout: SessionLayout,
    source: F,
    events: Sender<LinkEvent>,
) where
    S: SegmentSource + Send + 'static,
    F: Fn() -> Result<S> + Send + 'static,
{
    let (proven_tx, proven) = bounded::<Proven>(MAX_HANDSHAKES);
    let session_id = layout.session_id;
    let key = offer.whole_key();
    thread::spawn(move || {
        let busy = Arc::new(AtomicUsize::new(0));
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            if busy.load(Ordering::SeqCst) >= MAX_HANDSHAKES {
                continue;
            }
            busy.fetch_add(1, Ordering::SeqCst);
            let (busy, proven_tx, key) = (busy.clone(), proven_tx.clone(), key.clone());
            thread::spawn(move || {
                // (An error: someone without the key, or something else entirely.)
                let shook = handshake(stream, &key, session_id);
                busy.fetch_sub(1, Ordering::SeqCst);
                if let Ok(p) = shook {
                    let _ = proven_tx.send(p);
                }
            });
        }
    });
    thread::spawn(move || {
        let mut last: Option<Feedback> = None;
        for p in proven {
            let Ok(source) = source() else { return };
            if p.short_key {
                warn_short_key("the receiver");
            }
            let direct = DirectSender::new(layout, source, last.as_ref());
            let feedback = serve_one(p, direct, &events).unwrap_or(None);
            let _ = events.send(LinkEvent::Down);
            let complete = feedback.as_ref().is_some_and(|f| f.complete);
            last = feedback.or(last);
            if complete {
                return;
            }
        }
    });
}

/// A connection whose other end showed that it knows the key.
struct Proven {
    stream: TcpStream,
    to_receiver: Seal,
    to_sender: Seal,
    /// The receiver knew the first half of the key only (an older version).
    short_key: bool,
}

/// The sender's side of the handshake.
///
/// `key`: the whole key of the offer. A receiver from before 256-bit keys
/// knows its first 16 bytes only and greets with those: it is answered in
/// kind, with a warning (`Proven::short_key`).
fn handshake(stream: TcpStream, key: &[u8], session_id: u32) -> Result<Proven> {
    // (A system firewall may hand over a connection it has already cut:
    // every call on it then fails, and the next one is waited for.)
    stream.set_nodelay(true)?;
    let mut within = Deadline::new(&stream, HANDSHAKE_TIMEOUT);
    let mut hello = [0u8; MAGIC.len() + 4 + 16];
    within.read_exact(&mut hello)?;
    let session = u32::from_le_bytes(hello[MAGIC.len()..MAGIC.len() + 4].try_into().unwrap());
    if &hello[..MAGIC.len()] != MAGIC || session != session_id {
        bail!("not for this transfer");
    }
    let from_receiver: [u8; 16] = hello[MAGIC.len() + 4..].try_into().unwrap();
    let from_sender: [u8; 16] = rand::random();
    (&stream).write_all(&from_sender)?;
    // Nothing is sent before the receiver has shown that it knows the key:
    // all of it, or (an older version) its first half.
    let greeting = sealed_record(&mut within, MAX_GREETING)?.context("no greeting")?;
    let greeted = |key: &[u8]| {
        let (to_receiver, mut to_sender) = seals(key, &from_receiver, &from_sender);
        let hello = to_sender.open(&greeting).ok()?;
        (hello == HELLO.as_bytes()).then_some((to_receiver, to_sender))
    };
    let (seals, short_key) = match greeted(key) {
        Some(seals) => (seals, false),
        None if key.len() > 16 => (greeted(&key[..16]).context("no greeting")?, true),
        None => bail!("no greeting"),
    };
    stream.set_read_timeout(None)?;
    Ok(Proven {
        stream,
        to_receiver: seals.0,
        to_sender: seals.1,
        short_key,
    })
}

/// Returns the last feedback of the connection once it ends.
fn serve_one<S: SegmentSource + Send + 'static>(
    proven: Proven,
    direct: DirectSender<S>,
    events: &Sender<LinkEvent>,
) -> Result<Option<Feedback>> {
    let Proven {
        mut stream,
        mut to_receiver,
        mut to_sender,
        ..
    } = proven;
    // A receiver that stops reading must not block the sender forever.
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    if let (Ok(own), Ok(other)) = (stream.local_addr(), stream.peer_addr()) {
        log::line("link", || {
            format!("TCP: a receiver connected {}", path_said(own, other))
        });
    }
    let _ = events.send(LinkEvent::Up);

    let state = Arc::new((
        Mutex::new(Outgoing {
            direct,
            sent: 0,
            taken: 0,
            done: false,
            failed: false,
        }),
        Condvar::new(),
    ));
    let last = Arc::new(Mutex::new(None));
    let reader = {
        let (state, last, events) = (state.clone(), last.clone(), events.clone());
        let mut stream = stream.try_clone()?;
        thread::spawn(move || {
            // Lines: "A<n>" (n records taken in) and feedback codes.
            while let Ok(Some(message)) = to_sender.read(&mut stream, MAX_RECORD) {
                let text = String::from_utf8_lossy(&message);
                let mut out = state.0.lock().unwrap();
                for line in text.lines() {
                    if let Some(n) = line.strip_prefix('A') {
                        out.taken = n.parse().unwrap_or(out.taken);
                    } else if line.starts_with(feedback::PREFIX)
                        && let Ok(f) = Feedback::decode(line)
                    {
                        let settled = out.taken >= out.sent;
                        out.direct.apply_feedback(&f, settled);
                        out.done |= f.complete;
                        *last.lock().unwrap() = Some(f.clone());
                        let _ = events.send(LinkEvent::Feedback(f));
                    }
                }
                drop(out);
                state.1.notify_all();
            }
            state.0.lock().unwrap().failed = true;
            state.1.notify_all();
        })
    };

    let mut idle_since: Option<Instant> = None;
    loop {
        let mut out = state.0.lock().unwrap();
        if out.done || out.failed {
            break;
        }
        let mut message = Vec::with_capacity(MESSAGE_BYTES + SYMBOL_SIZE + 64);
        let mut records = 0;
        while message.len() < MESSAGE_BYTES {
            match out.direct.next_frame() {
                Ok(Some(frame)) => {
                    direct::pack(&mut message, &frame.encode());
                    records += 1;
                }
                Ok(None) => break,
                // A source error is not "nothing to send": stop instead of
                // idling forever on a broken spool.
                Err(_) => {
                    out.failed = true;
                    break;
                }
            }
        }
        if records == 0 {
            // Everything was sent; the receiver's report decides what follows.
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() > IDLE {
                out.direct.send_more();
                idle_since = None;
                continue;
            }
            drop(
                state
                    .1
                    .wait_timeout(out, Duration::from_millis(100))
                    .unwrap(),
            );
            continue;
        }
        idle_since = None;
        out.sent += records;
        drop(out);
        if to_receiver.write(&mut stream, &message).is_err() {
            break;
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = reader.join();
    Ok(last.lock().unwrap().take())
}

// ---------------------------------------------------------------- receiver

/// The receiver's end of a connection.
pub struct Link {
    /// Messages of packed records (see `qrsend_core::direct`). Ends when the
    /// connection does, or when none could be made.
    pub messages: Receiver<Vec<u8>>,
    /// Lines for the sender: "A<n>" and feedback codes.
    pub replies: Sender<String>,
    /// Closes once everything in `replies` went out.
    pub(crate) written: Receiver<()>,
}

impl Link {
    /// Waits (briefly) until the last replies have been sent.
    pub fn finish(self) {
        drop(self.replies);
        let _ = self.written.recv_timeout(Duration::from_secs(2));
    }
}

/// Connects to a sender that offered a connection, in the background.
pub fn connect(offer: TcpOffer, session_id: u32) -> Link {
    let (message_tx, messages) = bounded::<Vec<u8>>(8);
    let (replies, reply_rx) = unbounded::<String>();
    let (written_tx, written) = bounded::<()>(0);
    thread::spawn(move || {
        let Some(mut stream) = dial(&offer) else {
            log::line("link", || "TCP: no address of the offer answered".into());
            return;
        };
        let run = || -> Result<()> {
            stream.set_nodelay(true)?;
            let from_receiver: [u8; 16] = rand::random();
            let mut hello = MAGIC.to_vec();
            hello.extend_from_slice(&session_id.to_le_bytes());
            hello.extend_from_slice(&from_receiver);
            stream.write_all(&hello)?;
            let mut from_sender = [0u8; 16];
            Deadline::new(&stream, HANDSHAKE_TIMEOUT).read_exact(&mut from_sender)?;
            stream.set_read_timeout(None)?;
            if offer.more.is_none() {
                warn_short_key("the sender");
            }
            let (mut to_receiver, mut to_sender) =
                seals(&offer.whole_key(), &from_receiver, &from_sender);
            to_sender.write(&mut stream, HELLO.as_bytes())?;
            if let (Ok(own), Ok(other)) = (stream.local_addr(), stream.peer_addr()) {
                log::line("link", || {
                    format!("TCP: connected {}", path_said(own, other))
                });
            }
            let mut writer = stream.try_clone()?;
            thread::spawn(move || {
                for line in reply_rx {
                    if to_sender.write(&mut writer, line.as_bytes()).is_err() {
                        break;
                    }
                }
                // Said what there was to say (the last report included).
                let _ = writer.shutdown(std::net::Shutdown::Write);
                drop(written_tx);
            });
            while let Some(message) = to_receiver.read(&mut stream, MAX_RECORD)? {
                if message_tx.send(message).is_err() {
                    break;
                }
            }
            Ok(())
        };
        let _ = run();
    });
    Link {
        messages,
        replies,
        written,
    }
}

fn dial(offer: &TcpOffer) -> Option<TcpStream> {
    offer.addresses.iter().find_map(|a| {
        let ip: IpAddr = a.parse().ok()?;
        // Offers name LAN addresses; a scanned code must not make this
        // device connect to arbitrary public addresses.
        let local = match ip {
            IpAddr::V4(v4) => {
                v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || (v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]))
            }
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
            }
        };
        if !local {
            return None;
        }
        TcpStream::connect_timeout(&SocketAddr::new(ip, offer.port), CONNECT_TIMEOUT).ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_addresses_say() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for (address, kind) in [
            ("192.168.1.20", "v4 private"),
            ("172.20.10.2", "v4 private"),
            ("100.72.3.4", "v4 carrier"),
            ("192.0.0.2", "v4 transition"),
            ("169.254.3.4", "v4 link-local"),
            ("127.0.0.1", "v4 loopback"),
            ("8.8.8.8", "v4 public"),
            ("2400:4050:abcd:1200::5", "v6 global"),
            ("fe80::1", "v6 link-local"),
            ("fd12:3456::1", "v6 private"),
            ("::1", "v6 loopback"),
        ] {
            assert_eq!(address_kind(ip(address)), kind, "{address}");
        }
        assert_eq!(
            path_between(ip("192.168.1.20"), ip("192.168.1.31")),
            "local"
        );
        assert_eq!(
            path_between(ip("2400:4050:abcd:1200::1"), ip("2400:4050:abcd:1200::2")),
            "local"
        );
        assert_eq!(
            path_between(ip("2400:4050:abcd:1200::1"), ip("240a:61:1234:5678::2")),
            "internet"
        );
        assert_eq!(path_between(ip("8.8.8.8"), ip("1.1.1.1")), "internet");
    }

    #[test]
    fn sealed_records_round_trip_and_reject_tampering() {
        let key = [3u8; 16];
        let (mut a_out, _) = seals(&key, &[1; 16], &[2; 16]);
        let (mut b_in, _) = seals(&key, &[1; 16], &[2; 16]);
        let mut wire = Vec::new();
        a_out.write(&mut wire, b"first").unwrap();
        a_out.write(&mut wire, b"second").unwrap();
        let mut reader = &wire[..];
        assert_eq!(
            b_in.read(&mut reader, MAX_RECORD).unwrap().unwrap(),
            b"first"
        );
        assert_eq!(
            b_in.read(&mut reader, MAX_RECORD).unwrap().unwrap(),
            b"second"
        );
        assert!(b_in.read(&mut reader, MAX_RECORD).unwrap().is_none());

        // Another key, another connection (salt), a flipped bit, a record
        // out of order: all refused.
        let (mut other_key, _) = seals(&[4; 16], &[1; 16], &[2; 16]);
        assert!(other_key.read(&mut &wire[..], MAX_RECORD).is_err());
        let (mut other_salt, _) = seals(&key, &[9; 16], &[2; 16]);
        assert!(other_salt.read(&mut &wire[..], MAX_RECORD).is_err());
        let mut damaged = wire.clone();
        damaged[10] ^= 1;
        let (mut c, _) = seals(&key, &[1; 16], &[2; 16]);
        assert!(c.read(&mut &damaged[..], MAX_RECORD).is_err());
        let (mut d, _) = seals(&key, &[1; 16], &[2; 16]);
        let second = &wire[4 + 5 + 16..];
        assert!(d.read(&mut &second[..], MAX_RECORD).is_err());
        // The two directions do not share a key.
        let (_, mut back) = seals(&key, &[1; 16], &[2; 16]);
        assert!(back.read(&mut &wire[..], MAX_RECORD).is_err());
    }

    #[test]
    fn a_record_too_long_is_refused_before_it_is_read() {
        let (mut seal, _) = seals(&[3; 16], &[1; 16], &[2; 16]);
        let mut wire = Vec::new();
        seal.write(&mut wire, &[0; 100]).unwrap();
        let (mut other, _) = seals(&[3; 16], &[1; 16], &[2; 16]);
        assert!(other.read(&mut &wire[..], MAX_GREETING).is_err());
        // Only the length was looked at: 4 GiB announced, 4 bytes there.
        let (mut third, _) = seals(&[3; 16], &[1; 16], &[2; 16]);
        assert!(
            third
                .read(&mut &u32::MAX.to_le_bytes()[..], MAX_RECORD)
                .is_err()
        );
    }

    /// Anyone on the network can connect. Whoever does so without the key,
    /// saying nothing or a byte now and then, holds up neither the receiver
    /// that has the key nor the sender.
    #[test]
    fn a_receiver_from_before_256_bit_keys_is_answered_in_kind() {
        use qrsend_core::sender::MemorySource;
        let layout = SessionLayout {
            session_id: 7,
            flags: 0,
            seg_shift: 16,
            meta_len: 300,
            body_len: 50_000,
            symbol_size: SYMBOL_SIZE,
        };
        let source = || {
            Ok(MemorySource {
                meta: vec![1; 300],
                body: vec![2; 50_000],
                seg_shift: 16,
            })
        };
        let arrives = |offer: TcpOffer| {
            let link = connect(offer, 7);
            link.messages
                .recv_timeout(Duration::from_secs(3))
                .is_ok_and(|m| direct::unpack(&m).count() > 0)
        };
        // The offer holds a key of 256 bits; the two halves key differently.
        let (listener, offer) = listen(Some("127.0.0.1"), 0).unwrap();
        assert_eq!(offer.whole_key().len(), 32);
        let (events, _events) = unbounded();
        serve(listener, offer.clone(), layout, source, events);
        assert!(arrives(offer.clone()));
        // An older version reads the offer up to the first half of the key
        // and connects with that: served all the same.
        let older = TcpOffer {
            more: None,
            ..offer.clone()
        };
        assert_eq!(older.whole_key(), offer.key);
        assert!(arrives(older));
        // Someone with a wrong second half holds nothing: not served.
        let wrong = TcpOffer {
            more: Some([0; 16]),
            ..offer
        };
        assert!(!arrives(wrong));
    }

    #[test]
    fn a_stranger_on_the_network_holds_nothing_up() {
        use qrsend_core::sender::MemorySource;
        let (listener, offer) = listen(Some("127.0.0.1"), 0).unwrap();
        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), offer.port);
        let body: Vec<u8> = (0..100_000u32).map(|i| (i * 7) as u8).collect();
        let layout = SessionLayout {
            session_id: 42,
            flags: 0,
            seg_shift: 16,
            meta_len: 300,
            body_len: body.len() as u64,
            symbol_size: SYMBOL_SIZE,
        };
        let (events, _events) = unbounded();
        let body2 = body.clone();
        serve(
            listener,
            offer.clone(),
            layout,
            move || {
                Ok(MemorySource {
                    meta: vec![1; 300],
                    body: body2.clone(),
                    seg_shift: 16,
                })
            },
            events,
        );
        // One says nothing at all; another trickles its greeting.
        let _silent = TcpStream::connect(addr).unwrap();
        let mut trickle = TcpStream::connect(addr).unwrap();
        thread::spawn(move || {
            for b in MAGIC {
                if trickle.write_all(&[*b]).is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(400));
            }
        });
        thread::sleep(Duration::from_millis(100));
        let began = Instant::now();
        let link = connect(offer, 42);
        let first = link.messages.recv_timeout(Duration::from_secs(3));
        assert!(first.is_ok(), "nothing came within 3 s");
        assert!(began.elapsed() < HANDSHAKE_TIMEOUT);
        let frames = direct::unpack(&first.unwrap()).count();
        assert!(frames > 0);
    }
}
