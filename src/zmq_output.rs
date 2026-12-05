//! Kinefly-compatible ZMQ output.
//!
//! A PUB socket that speaks the ZeroMQ wire protocol the way libzmq does, so
//! every subscriber that worked with the Kinefly Docker bridge (pyzmq on
//! libzmq) works here too. That includes NetMQ releases that still speak
//! ZMTP 2.0, such as the NetMQ 4.0.0.x bundled with many Unity projects: a
//! ZMTP 3.0-only publisher gets no messages through to them. The handshake
//! follows libzmq's: send the signature, read the peer's, then continue in
//! ZMTP 3.0 (RFC 23, NULL mechanism) or fall back to ZMTP 2.0 (RFC 15) or,
//! for libzmq 2.x peers, ZMTP 1.0 (RFC 13).
//!
//! Each message is one frame of JSON, byte for byte what the bridge's
//! `json.dumps` produced under Python 2: the same key order, `", "` and
//! `": "` separators and Python's number format. Subscribers' topic
//! prefixes are honoured. Tracking never waits: like a libzmq PUB socket, a
//! subscriber more than `HIGH_WATER_MARK` messages behind misses messages.
use crate::tracker::Measurement;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Messages queued per subscriber before it misses some (libzmq's default).
pub const HIGH_WATER_MARK: usize = 1000;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a subscriber's threads check whether to go on while its socket
/// has nothing to read, or no room to write.
const POLL: Duration = Duration::from_millis(5);
/// Larger frames from a subscriber are refused; subscriptions are tiny.
const MAX_INCOMING_FRAME: u64 = 1 << 20;

/// The bridge's message (ros_zmq_bridge.py): left and right wing angles in
/// radians, their difference, and the frame's number and arrival time.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct KineflyMessage {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f64,
    pub pitch: f64,
    pub roll: f64,
    pub frame_number: u64,
    pub timestamp_unix: f64,
}
impl From<&Measurement> for KineflyMessage {
    fn from(m: &Measurement) -> Self {
        // The bridge reads angles[0], not a separately selected primary angle.
        let x = m.left.angles_rad.first().copied().unwrap_or(0.0) as f64;
        let y = m.right.angles_rad.first().copied().unwrap_or(0.0) as f64;
        Self {
            x,
            y,
            z: 0.0,
            yaw: x - y,
            pitch: 0.0,
            roll: 0.0,
            frame_number: m.sequence,
            timestamp_unix: (m.timestamp_ns / 1_000_000_000) as f64
                + (m.timestamp_ns % 1_000_000_000) as f64 / 1e9,
        }
    }
}
impl KineflyMessage {
    /// The JSON exactly as the bridge sent it. Python 2 orders a dict's keys
    /// by their hashes, which for these eight keys built in the bridge's
    /// order gives the order below.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"timestamp_unix\": {}, \"pitch\": {}, \"y\": {}, \"x\": {}, \"yaw\": {}, \"z\": {}, \"roll\": {}, \"frame_number\": {}}}",
            python_float(self.timestamp_unix),
            python_float(self.pitch),
            python_float(self.y),
            python_float(self.x),
            python_float(self.yaw),
            python_float(self.z),
            python_float(self.roll),
            self.frame_number
        )
    }

    /// Extends the Kinefly wire JSON with additive source-provenance and session
    /// fields expected by MATREX VR's `TrackerWireDecoder` while keeping the
    /// original eight keys in the exact bridge order.
    pub fn to_json_with_provenance(
        &self,
        source_kind: &str,
        source_fallback: bool,
        session_id: Option<&str>,
    ) -> String {
        let mut out = self.to_json();
        out.pop();
        let kind = serde_json::to_string(source_kind).unwrap_or_else(|_| "\"unknown\"".into());
        out.push_str(", \"source_kind\": ");
        out.push_str(&kind);
        out.push_str(", \"source_fallback\": ");
        out.push_str(if source_fallback { "true" } else { "false" });
        if let Some(session_id) = session_id {
            let sid = serde_json::to_string(session_id).unwrap_or_else(|_| "\"\"".into());
            out.push_str(", \"session_id\": ");
            out.push_str(&sid);
        }
        out.push('}');
        out
    }
}

/// A float as Python's `repr` (and so `json.dumps`) writes it: the shortest
/// digits that read back to the same value; fixed notation with at least one
/// decimal from 1e-4 up to 1e16, exponent notation such as `1e-05` or
/// `1.5e+16` outside it.
pub fn python_float(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    let sign = if x < 0.0 { "-" } else { "" };
    // Rust's `{:e}` gives the shortest round-trip digits, as Python does.
    let scientific = format!("{:e}", x.abs());
    let (mantissa, exponent) = scientific.split_once('e').expect("{:e} has an exponent");
    let exponent: i32 = exponent.parse().expect("{:e} exponent is an integer");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if !(-4..16).contains(&exponent) {
        let mut out = format!("{sign}{}", &digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        out.push_str(&format!("e{sign}{:02}", exponent.abs()));
        out
    } else if exponent < 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-exponent - 1) as usize))
    } else {
        let point = exponent as usize + 1;
        if digits.len() > point {
            format!("{sign}{}.{}", &digits[..point], &digits[point..])
        } else {
            format!("{sign}{digits}{}.0", "0".repeat(point - digits.len()))
        }
    }
}

/// `tcp://HOST:PORT` as libzmq accepts it: HOST is `*` (every IPv4
/// interface), an IP address, `[IPv6]` or a host name; PORT is nonzero.
pub fn parse_endpoint(endpoint: &str) -> Result<(String, u16)> {
    let rest = endpoint
        .strip_prefix("tcp://")
        .with_context(|| format!("ZMQ endpoint {endpoint:?} must start with tcp://"))?;
    let (host, port) = rest
        .rsplit_once(':')
        .with_context(|| format!("ZMQ endpoint {endpoint:?} needs a port: tcp://*:9871"))?;
    let port: u16 = port
        .parse()
        .ok()
        .filter(|p| *p > 0)
        .with_context(|| format!("ZMQ endpoint {endpoint:?} needs a port from 1 to 65535"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    ensure!(
        !host.is_empty(),
        "ZMQ endpoint {endpoint:?} needs a host, such as *"
    );
    Ok((host.to_owned(), port))
}

/// The socket types that may subscribe, in ZMTP 2.0 numbers and 3.0 names.
const PUB: u8 = 1;
const SUB: u8 = 2;
const XSUB: u8 = 10;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Protocol {
    /// ZMTP 3.0: frames may be commands.
    V3,
    /// ZMTP 2.0: data frames only.
    V2,
    /// ZMTP 1.0 (libzmq 2.x): each frame's length, flags included, comes first.
    V1,
}

enum Outgoing {
    Data(Arc<[u8]>),
    /// A ZMTP 3 command, such as PONG.
    Command(Vec<u8>),
}

struct Peer {
    queue: SyncSender<Outgoing>,
    topics: Mutex<Vec<Vec<u8>>>,
    alive: AtomicBool,
}
impl Peer {
    fn wants(&self, message: &[u8]) -> bool {
        self.topics
            .lock()
            .unwrap()
            .iter()
            .any(|t| message.starts_with(t))
    }
}

#[derive(Default)]
struct Shared {
    peers: Mutex<Vec<Arc<Peer>>>,
    /// One per connection, handshaking or not.
    threads: Mutex<Vec<JoinHandle<()>>>,
    stop: AtomicBool,
}

#[derive(Clone, Debug)]
struct Provenance {
    source_kind: String,
    source_fallback: bool,
    session_id: Option<String>,
}

pub struct ZmqPublisher {
    shared: Arc<Shared>,
    acceptor: Option<JoinHandle<()>>,
    address: SocketAddr,
    provenance: Option<Provenance>,
    /// Messages a subscriber missed because it fell behind.
    pub dropped: u64,
}
impl ZmqPublisher {
    pub fn new(endpoint: String) -> Result<Self> {
        let (host, port) = parse_endpoint(&endpoint)?;
        let host = if host == "*" {
            "0.0.0.0".to_owned()
        } else {
            host
        };
        let addresses: Vec<SocketAddr> = (host.as_str(), port)
            .to_socket_addrs()
            .with_context(|| format!("Resolve ZMQ endpoint {endpoint}"))?
            .collect();
        let listener = TcpListener::bind(&addresses[..])
            .with_context(|| format!("Bind ZMQ {endpoint}; use a unique port per instance"))?;
        let address = listener.local_addr()?;
        // Polling accept lets finish() stop it without a wake-up connection.
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared::default());
        let state = shared.clone();
        let acceptor = thread::Builder::new()
            .name("zmq-accept".into())
            .spawn(move || accept(listener, state))?;
        Ok(Self {
            shared,
            acceptor: Some(acceptor),
            address,
            provenance: None,
            dropped: 0,
        })
    }
    /// Attach source-provenance and session fields to subsequent wire frames.
    pub fn set_provenance(
        &mut self,
        source_kind: &str,
        source_fallback: bool,
        session_id: Option<&str>,
    ) {
        self.provenance = Some(Provenance {
            source_kind: source_kind.to_owned(),
            source_fallback,
            session_id: session_id.map(str::to_owned),
        });
    }
    /// Clear source-provenance metadata, reverting to the 8-field Kinefly wire JSON.
    pub fn clear_provenance(&mut self) {
        self.provenance = None;
    }
    /// Where the publisher listens (the port, when bound to port 0 in tests).
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }
    pub fn send(&mut self, measurement: &Measurement) -> Result<()> {
        let message = KineflyMessage::from(measurement);
        let json = match &self.provenance {
            Some(p) => message.to_json_with_provenance(
                &p.source_kind,
                p.source_fallback,
                p.session_id.as_deref(),
            ),
            None => message.to_json(),
        };
        self.send_bytes(json.into_bytes());
        Ok(())
    }
    /// Queues one message for every subscriber whose topics match; never blocks.
    pub fn send_bytes(&mut self, message: Vec<u8>) {
        let message: Arc<[u8]> = message.into();
        let mut peers = self.shared.peers.lock().unwrap();
        peers.retain(|p| p.alive.load(Ordering::Relaxed));
        for peer in peers.iter().filter(|p| p.wants(&message)) {
            match peer.queue.try_send(Outgoing::Data(message.clone())) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => self.dropped += 1,
                Err(TrySendError::Disconnected(_)) => peer.alive.store(false, Ordering::Relaxed),
            }
        }
    }
    /// Subscribers connected and past the handshake.
    pub fn subscribers(&self) -> usize {
        let peers = self.shared.peers.lock().unwrap();
        peers
            .iter()
            .filter(|p| p.alive.load(Ordering::Relaxed))
            .count()
    }
    pub fn finish(&mut self) -> Result<()> {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(acceptor) = self.acceptor.take() {
            acceptor
                .join()
                .map_err(|_| anyhow::anyhow!("ZMQ acceptor panicked"))?;
        }
        for peer in self.shared.peers.lock().unwrap().drain(..) {
            peer.alive.store(false, Ordering::Relaxed);
        }
        // Each connection's threads notice within POLL and close the socket.
        let threads: Vec<JoinHandle<()>> = self.shared.threads.lock().unwrap().drain(..).collect();
        for t in threads {
            let _ = t.join();
        }
        Ok(())
    }
}
impl Drop for ZmqPublisher {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn accept(listener: TcpListener, shared: Arc<Shared>) {
    while !shared.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                // Set explicitly: Linux hands accepted sockets out blocking,
                // macOS and Windows in the listener's mode.
                if stream.set_nonblocking(true).is_err() {
                    continue;
                }
                let state = shared.clone();
                let mut threads = shared.threads.lock().unwrap();
                threads.retain(|t| !t.is_finished());
                if let Ok(thread) = thread::Builder::new()
                    .name("zmq-subscriber".into())
                    .spawn(move || serve(stream, &state))
                {
                    threads.push(thread);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => thread::sleep(Duration::from_millis(25)),
        }
    }
}

/// A non-blocking socket used as a blocking one, which gives up as soon as
/// `go_on` says so. No thread ever blocks in a socket call, because on
/// Windows shutting a socket down from another thread doesn't wake it.
struct Polled<'a, F: Fn() -> bool> {
    stream: &'a TcpStream,
    go_on: F,
}
impl<F: Fn() -> bool> Polled<'_, F> {
    fn wait<T>(&self, mut attempt: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
        loop {
            match attempt() {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if !(self.go_on)() {
                        return Err(ErrorKind::TimedOut.into());
                    }
                    thread::sleep(POLL);
                }
                result => return result,
            }
        }
    }
}
impl<F: Fn() -> bool> Read for Polled<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut stream = self.stream;
        self.wait(|| stream.read(buf))
    }
}
impl<F: Fn() -> bool> Write for Polled<'_, F> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut stream = self.stream;
        self.wait(|| stream.write(buf))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One subscriber: the handshake, then this thread reads its subscriptions
/// while a second one writes its messages.
fn serve(stream: TcpStream, shared: &Shared) {
    // Matches the latency of libzmq, which turns Nagle's algorithm off.
    let _ = stream.set_nodelay(true);
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut handshaking = Polled {
        stream: &stream,
        go_on: || !shared.stop.load(Ordering::Relaxed) && Instant::now() < deadline,
    };
    let Ok(protocol) = handshake(&mut handshaking) else {
        return;
    };
    let (queue, outgoing) = sync_channel(HIGH_WATER_MARK);
    // libzmq 2.x subscribers filter messages themselves and never send
    // subscriptions, so, as libzmq does, they get every message.
    let everything = if protocol == Protocol::V1 {
        vec![Vec::new()]
    } else {
        Vec::new()
    };
    let peer = Arc::new(Peer {
        queue,
        topics: Mutex::new(everything),
        alive: AtomicBool::new(true),
    });
    {
        // Checked under the lock: finish() sets stop before it empties the list.
        let mut peers = shared.peers.lock().unwrap();
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        peers.push(peer.clone());
    }
    thread::scope(|scope| {
        let (stream, peer) = (&stream, &*peer);
        let writer = thread::Builder::new()
            .name("zmq-write".into())
            .spawn_scoped(scope, move || write_loop(stream, protocol, outgoing, peer));
        if writer.is_ok() {
            read_loop(stream, protocol, peer);
        }
        peer.alive.store(false, Ordering::Relaxed);
        // Wake the writer if it waits on an empty queue.
        let _ = peer.queue.try_send(Outgoing::Command(Vec::new()));
    });
}

/// Ends when the subscriber is gone or finish() is called.
fn write_loop(stream: &TcpStream, protocol: Protocol, outgoing: Receiver<Outgoing>, peer: &Peer) {
    let mut out = Polled {
        stream,
        go_on: || peer.alive.load(Ordering::Relaxed),
    };
    while let Ok(item) = outgoing.recv() {
        if !peer.alive.load(Ordering::Relaxed) {
            break;
        }
        let ok = match item {
            Outgoing::Data(body) => write_frame(&mut out, protocol, 0, &body).is_ok(),
            Outgoing::Command(body) if body.is_empty() => true,
            Outgoing::Command(body) => write_frame(&mut out, protocol, COMMAND, &body).is_ok(),
        };
        if !ok {
            peer.alive.store(false, Ordering::Relaxed);
            break;
        }
    }
}

/// Subscriptions arrive as messages (`\x01topic`, `\x00topic` to cancel) or,
/// from ZMTP 3.1 peers, as SUBSCRIBE and CANCEL commands.
fn read_loop(stream: &TcpStream, protocol: Protocol, peer: &Peer) {
    let alive = || peer.alive.load(Ordering::Relaxed);
    let mut input = Polled {
        stream,
        go_on: alive,
    };
    while alive()
        && let Ok((flags, body)) = read_frame(&mut input, protocol)
    {
        if flags & COMMAND != 0 && protocol == Protocol::V3 {
            let Some((name, data)) = command(&body) else {
                continue;
            };
            match name {
                b"SUBSCRIBE" => subscribe(peer, data, true),
                b"CANCEL" => subscribe(peer, data, false),
                b"PING" if data.len() >= 2 => {
                    let mut pong = vec![4];
                    pong.extend_from_slice(b"PONG");
                    pong.extend_from_slice(&data[2..]);
                    let _ = peer.queue.try_send(Outgoing::Command(pong));
                }
                _ => {}
            }
        } else if let Some((&kind, topic)) = body.split_first() {
            match kind {
                1 => subscribe(peer, topic, true),
                0 => subscribe(peer, topic, false),
                _ => {}
            }
        }
    }
}

fn subscribe(peer: &Peer, topic: &[u8], add: bool) {
    let mut topics = peer.topics.lock().unwrap();
    if add {
        topics.push(topic.to_vec());
    } else if let Some(i) = topics.iter().position(|t| t == topic) {
        topics.swap_remove(i);
    }
}

const MORE: u8 = 0x01;
const LONG: u8 = 0x02;
const COMMAND: u8 = 0x04;

fn write_frame(
    stream: &mut impl Write,
    protocol: Protocol,
    flags: u8,
    body: &[u8],
) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(body.len() + 10);
    if protocol == Protocol::V1 {
        let length = body.len() as u64 + 1;
        if length < 255 {
            frame.push(length as u8);
        } else {
            frame.push(0xff);
            frame.extend(length.to_be_bytes());
        }
        frame.push(flags);
    } else if body.len() < 256 {
        frame.extend([flags, body.len() as u8]);
    } else {
        frame.push(flags | LONG);
        frame.extend((body.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(body);
    stream.write_all(&frame)
}

fn read_frame(stream: &mut impl Read, protocol: Protocol) -> Result<(u8, Vec<u8>)> {
    let mut byte = [0u8];
    stream.read_exact(&mut byte)?;
    let (flags, size) = if protocol == Protocol::V1 {
        let length = match byte[0] {
            0xff => read_u64(stream)?,
            short => short as u64,
        };
        ensure!(length >= 1, "ZMTP 1.0 frame without flags");
        stream.read_exact(&mut byte)?;
        (byte[0], length - 1)
    } else if byte[0] & LONG != 0 {
        (byte[0], read_u64(stream)?)
    } else {
        let flags = byte[0];
        stream.read_exact(&mut byte)?;
        (flags, byte[0] as u64)
    };
    ensure!(
        size <= MAX_INCOMING_FRAME,
        "ZMQ frame of {size} bytes refused"
    );
    let mut body = vec![0u8; size as usize];
    stream.read_exact(&mut body)?;
    Ok((flags & !MORE, body))
}

fn read_u64(stream: &mut impl Read) -> std::io::Result<u64> {
    let mut bytes = [0u8; 8];
    stream.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

/// A ZMTP 3 command's name and data.
fn command(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&length, rest) = body.split_first()?;
    (rest.len() >= length as usize).then(|| rest.split_at(length as usize))
}

/// libzmq's handshake, as the publishing side: ZMTP 3.0 with the NULL
/// mechanism when the peer supports it, else ZMTP 2.0, else ZMTP 1.0.
fn handshake(s: &mut (impl Read + Write)) -> Result<Protocol> {
    // To a ZMTP 1.0 peer, the signature reads as an empty identity message.
    s.write_all(&[0xff, 0, 0, 0, 0, 0, 0, 0, 1, 0x7f])?;
    let mut signature = [0u8; 10];
    s.read_exact(&mut signature[..1])?;
    if signature[0] != 0xff {
        // A ZMTP 1.0 peer sends no signature, only its identity message:
        // this byte is its length, flags included.
        ensure!(signature[0] >= 1, "ZMTP 1.0 identity without flags");
        s.read_exact(&mut vec![0u8; signature[0] as usize])?;
        return Ok(Protocol::V1);
    }
    s.read_exact(&mut signature[1..])?;
    if signature[9] & 1 == 0 {
        // A ZMTP 1.0 identity of 254 bytes or more; byte 9 was its flags.
        let length = u64::from_be_bytes(signature[1..9].try_into().unwrap());
        ensure!(
            (1..=MAX_INCOMING_FRAME).contains(&length),
            "Malformed ZMTP 1.0 identity"
        );
        s.read_exact(&mut vec![0u8; length as usize - 1])?;
        return Ok(Protocol::V1);
    }
    s.write_all(&[3])?;
    let mut revision = [0u8];
    s.read_exact(&mut revision)?;
    if revision[0] >= 3 {
        // ZMTP 3.0: minor version, mechanism, as-server, filler.
        let mut rest = [0u8; 53];
        rest[1..5].copy_from_slice(b"NULL");
        s.write_all(&rest)?;
        let mut theirs = [0u8; 53];
        s.read_exact(&mut theirs)?;
        ensure!(
            &theirs[1..5] == b"NULL" && theirs[5..21].iter().all(|&b| b == 0),
            "Only the NULL security mechanism is supported"
        );
        let mut ready = vec![5];
        ready.extend_from_slice(b"READY");
        ready.push(11);
        ready.extend_from_slice(b"Socket-Type");
        ready.extend_from_slice(&3u32.to_be_bytes());
        ready.extend_from_slice(b"PUB");
        write_frame(s, Protocol::V3, COMMAND, &ready)?;
        let (flags, body) = read_frame(s, Protocol::V3)?;
        ensure!(flags & COMMAND != 0, "Expected a READY command");
        let (name, mut properties) = command(&body).context("Malformed READY")?;
        ensure!(name == b"READY", "Expected a READY command");
        while !properties.is_empty() {
            let (key, rest) = command(properties).context("Malformed READY property")?;
            ensure!(rest.len() >= 4, "Malformed READY property");
            let length = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            ensure!(rest.len() >= 4 + length, "Malformed READY property");
            let value = &rest[4..4 + length];
            if key.eq_ignore_ascii_case(b"Socket-Type") {
                ensure!(
                    value == b"SUB" || value == b"XSUB",
                    "Only SUB and XSUB sockets may connect to a PUB socket"
                );
            }
            properties = &rest[4 + length..];
        }
        Ok(Protocol::V3)
    } else {
        // ZMTP 2.0 (revision 1), or ZMTP 1.0 framing after a signature
        // (revision 0): socket types, then each side's identity.
        let protocol = if revision[0] == 0 {
            Protocol::V1
        } else {
            Protocol::V2
        };
        s.write_all(&[PUB])?;
        let mut kind = [0u8];
        s.read_exact(&mut kind)?;
        ensure!(
            kind[0] == SUB || kind[0] == XSUB,
            "Only SUB and XSUB sockets may connect to a PUB socket"
        );
        write_frame(s, protocol, 0, &[])?;
        read_frame(s, protocol)?;
        Ok(protocol)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn floats_are_written_as_python_writes_them() {
        // Expected strings from Python's json.dumps.
        for (value, python) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (0.25, "0.25"),
            (-0.5, "-0.5"),
            (0.695575475692749, "0.695575475692749"),
            (1e-05, "1e-05"),
            (3.2e-05, "3.2e-05"),
            (-4.5e-05, "-4.5e-05"),
            (0.0001, "0.0001"),
            (0.00012345, "0.00012345"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (123456789012345680.0, "1.2345678901234568e+17"),
            (1791899197.2829123, "1791899197.2829123"),
            (1700000000.125, "1700000000.125"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (0.1 + 0.2, "0.30000000000000004"),
            (12.0, "12.0"),
            (100.0, "100.0"),
        ] {
            assert_eq!(python_float(value), python, "{value:e}");
        }
    }
    #[test]
    fn the_message_is_the_bridges_bytes() {
        let m = KineflyMessage {
            x: 0.25,
            y: -0.5,
            z: 0.0,
            yaw: 0.75,
            pitch: 0.0,
            roll: 0.0,
            frame_number: 77,
            timestamp_unix: 1700000000.125,
        };
        // Python 2.7: json.dumps({"x": 0.25, "y": -0.5, "z": 0.0, "yaw": 0.75,
        // "pitch": 0.0, "roll": 0.0, "frame_number": 77,
        // "timestamp_unix": 1700000000.125})
        assert_eq!(
            m.to_json(),
            r#"{"timestamp_unix": 1700000000.125, "pitch": 0.0, "y": -0.5, "x": 0.25, "yaw": 0.75, "z": 0.0, "roll": 0.0, "frame_number": 77}"#
        );
        let parsed: KineflyMessage = serde_json::from_str(&m.to_json()).unwrap();
        assert_eq!(parsed, m);
    }
    #[test]
    fn provenance_extends_bridge_json_additively() {
        let m = KineflyMessage {
            x: 0.25,
            y: -0.5,
            z: 0.0,
            yaw: 0.75,
            pitch: 0.0,
            roll: 0.0,
            frame_number: 77,
            timestamp_unix: 1700000000.125,
        };
        let sid = "0123456789abcdef0123456789abcdef";
        let with_prov = m.to_json_with_provenance("camera", false, Some(sid));
        assert!(with_prov.starts_with(
            r#"{"timestamp_unix": 1700000000.125, "pitch": 0.0, "y": -0.5, "x": 0.25, "yaw": 0.75, "z": 0.0, "roll": 0.0, "frame_number": 77, "#
        ));
        let parsed: KineflyMessage = serde_json::from_str(&with_prov).unwrap();
        assert_eq!(parsed, m);
        let value: serde_json::Value = serde_json::from_str(&with_prov).unwrap();
        assert_eq!(value["source_kind"], "camera");
        assert_eq!(value["source_fallback"], false);
        assert_eq!(value["session_id"], sid);

        let without_sid = m.to_json_with_provenance("demo", true, None);
        let value2: serde_json::Value = serde_json::from_str(&without_sid).unwrap();
        assert_eq!(value2["source_kind"], "demo");
        assert_eq!(value2["source_fallback"], true);
        assert!(value2.get("session_id").is_none());
    }
    #[test]
    fn endpoints_are_parsed_like_libzmq() {
        assert_eq!(parse_endpoint("tcp://*:9871").unwrap(), ("*".into(), 9871));
        assert_eq!(
            parse_endpoint("tcp://127.0.0.1:5").unwrap(),
            ("127.0.0.1".into(), 5)
        );
        assert_eq!(
            parse_endpoint("tcp://[::1]:9871").unwrap(),
            ("::1".into(), 9871)
        );
        for bad in [
            "udp://*:9871",
            "tcp://*",
            "tcp://*:0",
            "tcp://*:70000",
            "tcp://:9871",
        ] {
            assert!(parse_endpoint(bad).is_err(), "{bad}");
        }
    }
}
