//! Unicast PTPv2 clock for buffered playback. The standalone Apple TV trial
//! offers the sender timeline first. Other sessions follow the receiver.

use anyhow::Result;
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PTP_EVENT_PORT: u16 = 319;
const PTP_GENERAL_PORT: u16 = 320;

const PTP_MSG_SYNC: u8 = 0x0;
const PTP_MSG_DELAY_REQ: u8 = 0x1;
const PTP_MSG_PDELAY_REQ: u8 = 0x2;
const PTP_MSG_PDELAY_RESP: u8 = 0x3;
const PTP_MSG_PDELAY_FOLLOW_UP: u8 = 0xA;
const PTP_MSG_FOLLOW_UP: u8 = 0x8;
const PTP_MSG_DELAY_RESP: u8 = 0x9;
const PTP_MSG_ANNOUNCE: u8 = 0xB;
const PTP_MSG_SIGNALING: u8 = 0xC;

const PTP_LOCAL_PORT_NUMBER: u16 = 0x8001;

const SMOOTHING_CLAMP_LIMIT: i64 = -2_500_000;
const SMOOTHING_FAST_DIV: i64 = 1;
const SMOOTHING_SLOW_DIV: i64 = 16;
const SMOOTHING_DRIFT_DIV: i64 = 256;
const SMOOTHING_ACQUIRE_NS: u128 = 1_000_000_000;

#[derive(Clone, Copy, Default)]
pub struct PtpAnchor {
    pub timeline_id: u64,
    pub seconds: u64,
    pub fraction: u64,
}

#[derive(Clone, Copy, Default)]
struct SyncRecord {
    seq: u16,
    local_ns: u64,
    consumed: bool,
    populated: bool,
}

struct Smoothing {
    smoothed_offset_ns: i64,
    acq_start: Instant,
}

#[derive(Clone, Copy, Debug)]
enum Role {
    Waiting,
    Offering(Instant),
    Serving { first: Instant, last: Instant, probes: u32 },
    Following,
}

impl Role {
    fn offers_clock(self) -> bool {
        matches!(self, Self::Offering(_) | Self::Serving { .. })
    }

    // Three quick exchanges or a longer settling window give a receiver
    // time to estimate its offset before it gets a playback anchor.
    fn probe(&mut self, now: Instant) {
        *self = match *self {
            Self::Offering(_) => Self::Serving {
                first: now,
                last: now,
                probes: 1,
            },
            Self::Serving { first, probes, .. } => Self::Serving {
                first,
                last: now,
                probes: probes.saturating_add(1),
            },
            role => role,
        };
    }

    fn settled(self, now: Instant) -> bool {
        match self {
            Self::Serving { first, last, probes } => {
                now.duration_since(last) < Duration::from_secs(3)
                    && (now.duration_since(first) >= Duration::from_millis(1250)
                        || (probes >= 3 && now.duration_since(first) >= Duration::from_millis(250)))
            }
            _ => false,
        }
    }

    fn expire_offer(&mut self, now: Instant) -> bool {
        if matches!(*self, Self::Offering(start) if now.duration_since(start) >= Duration::from_secs(3)) {
            *self = Self::Following;
            return true;
        }
        false
    }
}

struct Shared {
    role: Mutex<Role>,
    peer_event: SocketAddrV4,
    peer_general: SocketAddrV4,
    clock_id: u64,
    offset_ns: AtomicI64,
    offset_valid: AtomicBool,
    gm_clock_id: AtomicU64,
    gm_valid: AtomicBool,
    delay_resp: AtomicI64,
    done: AtomicBool,
    sync_cache: Mutex<[SyncRecord; 16]>,
    sync_cache_pos: Mutex<usize>,
    smoothing: Mutex<Smoothing>,
}

pub struct PtpClock {
    shared: Arc<Shared>,
    // Held to keep the sockets alive for the clock's lifetime; the worker
    // threads operate on their own Arc clones.
    #[allow(dead_code)]
    event_conn: Arc<UdpSocket>,
    #[allow(dead_code)]
    general_conn: Arc<UdpSocket>,
    // Behind a Mutex so a shared (Arc) clock can be stopped through `&self` —
    // both speakers of a stereo pair hold the same clock.
    handles: Mutex<Vec<JoinHandle<()>>>,
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

fn random_u64() -> u64 {
    rand::RngCore::next_u64(&mut rand::thread_rng())
}

fn ns_to_frac64(ns: u64) -> u64 {
    let hi = ((ns as u128) << 32) / 1_000_000_000;
    let rem = ((ns as u128) << 32) % 1_000_000_000;
    ((hi << 32) | ((rem << 32) / 1_000_000_000)) as u64
}

fn ptp_timestamp_to_ns(b: &[u8]) -> u64 {
    let secs = (b[0] as u64) << 40
        | (b[1] as u64) << 32
        | (b[2] as u64) << 24
        | (b[3] as u64) << 16
        | (b[4] as u64) << 8
        | (b[5] as u64);
    let nanos = u32::from_be_bytes([b[6], b[7], b[8], b[9]]) as u64;
    secs * 1_000_000_000 + nanos
}

fn listen_ptp_udp(port: u16) -> Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    sock.set_reuse_port(true)?;
    let addr: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    sock.bind(&addr.into()).map_err(|e| bind_error(e, port))?;
    let std_sock: UdpSocket = sock.into();
    std_sock.set_read_timeout(Some(Duration::from_millis(250)))?;
    Ok(std_sock)
}

pub(crate) fn bind_error(error: std::io::Error, port: u16) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        anyhow::Error::new(crate::session::SessionError::PtpPermission)
    } else {
        anyhow::Error::new(error).context(format!("bind PTP UDP :{port}"))
    }
}

impl PtpClock {
    pub fn start(peer_ip: Ipv4Addr) -> Result<Self> {
        Self::with_sockets(
            peer_ip,
            (PTP_EVENT_PORT, PTP_GENERAL_PORT),
            listen_ptp_udp(PTP_EVENT_PORT)?,
            listen_ptp_udp(PTP_GENERAL_PORT)?,
            None,
        )
    }

    pub(crate) fn apple_tv(peer: Ipv4Addr, id: u64) -> Result<Self> {
        Self::with_sockets(
            peer,
            (PTP_EVENT_PORT, PTP_GENERAL_PORT),
            listen_ptp_udp(PTP_EVENT_PORT)?,
            listen_ptp_udp(PTP_GENERAL_PORT)?,
            Some(id),
        )
    }

    pub(crate) fn peers_registered(&self, follow_tv: bool) {
        let mut role = self.shared.role.lock().unwrap();
        if matches!(*role, Role::Waiting) {
            if follow_tv {
                log::info!("Apple TV PTP: following receiver by request");
                *role = Role::Following;
                return;
            }
            log::info!("Apple TV PTP: offering sender clock {:#x}", self.clock_id());
            *role = Role::Offering(Instant::now());
        }
    }

    #[cfg(test)]
    pub(crate) fn locked(timeline_id: u64) -> Self {
        let clock = Self::with_sockets(
            Ipv4Addr::LOCALHOST,
            (PTP_EVENT_PORT, PTP_GENERAL_PORT),
            listen_ptp_udp(0).unwrap(),
            listen_ptp_udp(0).unwrap(),
            None,
        )
        .unwrap();
        clock.shared.gm_clock_id.store(timeline_id, Ordering::Relaxed);
        clock.shared.offset_valid.store(true, Ordering::Relaxed);
        clock.shared.gm_valid.store(true, Ordering::Relaxed);
        clock
    }

    #[cfg(test)]
    pub(crate) fn workers(&self) -> usize {
        self.handles.lock().unwrap().len()
    }

    fn with_sockets(
        peer_ip: Ipv4Addr,
        ports: (u16, u16),
        event_conn: UdpSocket,
        general_conn: UdpSocket,
        tv_id: Option<u64>,
    ) -> Result<Self> {
        let event_conn = Arc::new(event_conn);
        let general_conn = Arc::new(general_conn);

        let shared = Arc::new(Shared {
            peer_event: SocketAddrV4::new(peer_ip, ports.0),
            peer_general: SocketAddrV4::new(peer_ip, ports.1),
            clock_id: tv_id.unwrap_or_else(random_u64),
            role: Mutex::new(if tv_id.is_some() {
                Role::Waiting
            } else {
                Role::Following
            }),
            offset_ns: AtomicI64::new(0),
            offset_valid: AtomicBool::new(false),
            gm_clock_id: AtomicU64::new(0),
            gm_valid: AtomicBool::new(false),
            delay_resp: AtomicI64::new(0),
            done: AtomicBool::new(false),
            sync_cache: Mutex::new([SyncRecord::default(); 16]),
            sync_cache_pos: Mutex::new(0),
            smoothing: Mutex::new(Smoothing {
                smoothed_offset_ns: 0,
                acq_start: Instant::now(),
            }),
        });

        let mut handles = Vec::new();
        for conn in [event_conn.clone(), general_conn.clone()] {
            let sh = shared.clone();
            let ev = event_conn.clone();
            let ge = general_conn.clone();
            handles.push(std::thread::spawn(move || read_loop(sh, conn, ev, ge)));
        }
        {
            let sh = shared.clone();
            let ev = event_conn.clone();
            let ge = general_conn.clone();
            handles.push(std::thread::spawn(move || send_loop(sh, ev, ge)));
        }

        Ok(Self {
            shared,
            event_conn,
            general_conn,
            handles: Mutex::new(handles),
        })
    }

    pub fn ready(&self) -> bool {
        let role = *self.shared.role.lock().unwrap();
        if matches!(role, Role::Following) {
            self.shared.offset_valid.load(Ordering::Relaxed) && self.shared.gm_valid.load(Ordering::Relaxed)
        } else {
            role.settled(Instant::now())
        }
    }

    /// Our announced PTP clock identity, used as `timingPeerInfo.ClockID`.
    pub fn clock_id(&self) -> u64 {
        self.shared.clock_id
    }

    pub fn delay_responses(&self) -> i64 {
        self.shared.delay_resp.load(Ordering::Relaxed)
    }

    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.ready() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.ready()
    }

    pub fn anchor_after(&self, latency: Duration) -> Option<PtpAnchor> {
        if !self.ready() {
            return None;
        }
        let now = now_ns();
        let (timeline_id, offset) = if self.shared.role.lock().unwrap().offers_clock() {
            (self.clock_id(), 0)
        } else {
            (
                self.shared.gm_clock_id.load(Ordering::Relaxed),
                self.shared.offset_ns.load(Ordering::Relaxed),
            )
        };
        let lat = latency.as_nanos() as i64;
        let master = now as i64 + offset + lat;
        if master < 0 {
            return None;
        }
        let secs = master as u64 / 1_000_000_000;
        let nanos = master as u64 % 1_000_000_000;
        log::debug!("PTP anchor: now_ns={now} offset={offset} lat={lat} master={master} secs={secs} nanos={nanos}");
        Some(PtpAnchor {
            timeline_id,
            seconds: secs,
            fraction: ns_to_frac64(nanos),
        })
    }

    /// Idempotent; safe to call through a shared `Arc` from either speaker.
    pub fn stop(&self) {
        self.shared.done.store(true, Ordering::Relaxed);
        let handles: Vec<JoinHandle<()>> = self.handles.lock().unwrap().drain(..).collect();
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for PtpClock {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Shared {
    fn update_offset(&self, raw_offset: i64) {
        let mut sm = self.smoothing.lock().unwrap();
        if !self.offset_valid.load(Ordering::Relaxed) {
            sm.smoothed_offset_ns = raw_offset;
            sm.acq_start = Instant::now();
            self.offset_ns.store(raw_offset, Ordering::Relaxed);
            self.offset_valid.store(true, Ordering::Relaxed);
            return;
        }
        let mut jitter = raw_offset - sm.smoothed_offset_ns;
        let elapsed = sm.acq_start.elapsed().as_nanos();
        if jitter < 0 {
            if jitter < SMOOTHING_CLAMP_LIMIT {
                jitter = SMOOTHING_CLAMP_LIMIT;
            }
            sm.smoothed_offset_ns += jitter / SMOOTHING_DRIFT_DIV;
        } else if elapsed < SMOOTHING_ACQUIRE_NS {
            sm.smoothed_offset_ns += jitter / SMOOTHING_FAST_DIV;
        } else {
            sm.smoothed_offset_ns += jitter / SMOOTHING_SLOW_DIV;
        }
        self.offset_ns.store(sm.smoothed_offset_ns, Ordering::Relaxed);
    }

    fn record_sync(&self, seq: u16, recv_ns: u64) {
        let mut cache = self.sync_cache.lock().unwrap();
        let mut pos = self.sync_cache_pos.lock().unwrap();
        cache[*pos] = SyncRecord {
            seq,
            local_ns: recv_ns,
            consumed: false,
            populated: true,
        };
        *pos = (*pos + 1) % 16;
    }

    fn consume_sync(&self, seq: u16) -> Option<u64> {
        let mut cache = self.sync_cache.lock().unwrap();
        for rec in cache.iter_mut() {
            if rec.populated && !rec.consumed && rec.seq == seq {
                rec.consumed = true;
                return Some(rec.local_ns);
            }
        }
        None
    }
}

fn read_loop(shared: Arc<Shared>, conn: Arc<UdpSocket>, event_conn: Arc<UdpSocket>, general_conn: Arc<UdpSocket>) {
    let mut buf = [0u8; 512];
    loop {
        if shared.done.load(Ordering::Relaxed) {
            return;
        }
        let (n, from) = match conn.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let from_ip = match from.ip() {
            IpAddr::V4(v4) => v4,
            _ => continue,
        };
        if n < 34 || from_ip != *shared.peer_event.ip() {
            continue;
        }
        handle_message(&shared, &buf[..n], &event_conn, &general_conn);
    }
}

fn handle_message(shared: &Arc<Shared>, pkt: &[u8], event_conn: &UdpSocket, general_conn: &UdpSocket) {
    let msg_type = pkt[0] & 0x0F;
    let seq = u16::from_be_bytes([pkt[30], pkt[31]]);

    let role = *shared.role.lock().unwrap();
    if role.offers_clock() {
        let size = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
        if size < 34 || size > pkt.len() || pkt[1] & 0x0f != 2 {
            return;
        }
        let pkt = &pkt[..size];
        match msg_type {
            PTP_MSG_DELAY_REQ | PTP_MSG_PDELAY_REQ if size >= 44 => {
                if answer_delay(shared, pkt, event_conn, general_conn) {
                    let mut role = shared.role.lock().unwrap();
                    if matches!(*role, Role::Offering(_)) {
                        log::info!("Apple TV PTP: receiver is measuring the sender clock");
                    }
                    role.probe(Instant::now());
                }
            }
            PTP_MSG_SIGNALING => grant_unicast(shared, pkt, general_conn),
            _ => {}
        }
        return;
    }
    if matches!(role, Role::Waiting) {
        return;
    }

    if msg_type == PTP_MSG_ANNOUNCE && pkt.len() >= 64 {
        let gm = u64::from_be_bytes(pkt[53..61].try_into().unwrap());
        if gm != 0 {
            shared.gm_clock_id.store(gm, Ordering::Relaxed);
            shared.gm_valid.store(true, Ordering::Relaxed);
        }
    }

    match msg_type {
        PTP_MSG_SYNC => {
            let local_ns = now_ns();
            shared.record_sync(seq, local_ns);
            // One-step clock: origin timestamp is in the Sync message itself.
            if pkt.len() >= 44 {
                let origin_ns = ptp_timestamp_to_ns(&pkt[34..44]);
                if origin_ns > 0 {
                    shared.consume_sync(seq);
                    shared.update_offset(origin_ns as i64 - local_ns as i64);
                }
            }
        }
        PTP_MSG_FOLLOW_UP => {
            if pkt.len() >= 44 {
                let origin_ns = ptp_timestamp_to_ns(&pkt[34..44]);
                if let Some(local_ns) = shared.consume_sync(seq) {
                    shared.update_offset(origin_ns as i64 - local_ns as i64);
                }
            }
        }
        PTP_MSG_DELAY_RESP => {
            shared.delay_resp.fetch_add(1, Ordering::Relaxed);
        }
        PTP_MSG_SIGNALING => {
            send_signaling_interval(shared, general_conn, seq.wrapping_add(1));
        }
        _ => {}
    }
}

fn fill_common(pkt: &mut [u8], shared: &Shared, msg_type: u8, seq: u16, control: u8, interval: u8) {
    pkt[0] = 0x10 | msg_type;
    pkt[1] = 0x02;
    let len = pkt.len() as u16;
    pkt[2..4].copy_from_slice(&len.to_be_bytes());
    pkt[6] = 0x04;
    pkt[7] = 0x08;
    pkt[20..28].copy_from_slice(&shared.clock_id.to_be_bytes());
    pkt[28..30].copy_from_slice(&PTP_LOCAL_PORT_NUMBER.to_be_bytes());
    pkt[30..32].copy_from_slice(&seq.to_be_bytes());
    pkt[32] = control;
    pkt[33] = interval;
}

fn send_announce(shared: &Shared, general_conn: &UdpSocket, seq: u16, offer: bool) {
    let mut pkt = vec![0u8; 76];
    fill_common(&mut pkt, shared, PTP_MSG_ANNOUNCE, seq, 0x05, 0xFE);
    pkt[44..46].copy_from_slice(&37u16.to_be_bytes());
    if offer {
        pkt[33] = 0; // one second
    }
    pkt[47] = if offer { 128 } else { 250 };
    pkt[48] = 248;
    pkt[49] = 0x21;
    pkt[50] = 0x43;
    pkt[51] = 0x6A;
    pkt[52] = 240;
    pkt[53..61].copy_from_slice(&shared.clock_id.to_be_bytes());
    pkt[63] = 0xA0;
    pkt[65] = 0x08;
    pkt[67] = 0x08;
    pkt[68..76].copy_from_slice(&shared.clock_id.to_be_bytes());
    let _ = general_conn.send_to(&pkt, shared.peer_general);
}

fn send_sync(shared: &Shared, event_conn: &UdpSocket, seq: u16) {
    let mut pkt = vec![0u8; 44];
    fill_common(&mut pkt, shared, PTP_MSG_SYNC, seq, 0x00, 0xFD);
    pkt[6] = 0x06;
    let _ = event_conn.send_to(&pkt, shared.peer_event);
}

fn send_follow_up(shared: &Shared, general_conn: &UdpSocket, seq: u16, origin_ns: u64) {
    let mut pkt = vec![0u8; 96];
    fill_common(&mut pkt, shared, PTP_MSG_FOLLOW_UP, seq, 0x02, 0xFD);
    put_timestamp(&mut pkt, origin_ns);
    pkt[44..54].copy_from_slice(&[0x00, 0x03, 0x00, 0x1c, 0x00, 0x80, 0xc2, 0x00, 0x00, 0x01]);
    pkt[76..86].copy_from_slice(&[0x00, 0x03, 0x00, 0x10, 0x00, 0x0d, 0x93, 0x00, 0x00, 0x04]);
    pkt[86..94].copy_from_slice(&shared.clock_id.to_be_bytes());
    let _ = general_conn.send_to(&pkt, shared.peer_general);
}

fn put_timestamp(pkt: &mut [u8], ns: u64) {
    pkt[34..40].copy_from_slice(&(ns / 1_000_000_000).to_be_bytes()[2..]);
    pkt[40..44].copy_from_slice(&((ns % 1_000_000_000) as u32).to_be_bytes());
}

fn delay_reply(shared: &Shared, request: &[u8], kind: u8, timestamp: u64) -> [u8; 54] {
    let mut reply = [0; 54];
    let seq = u16::from_be_bytes([request[30], request[31]]);
    let control = if kind == PTP_MSG_DELAY_RESP { 3 } else { 5 };
    fill_common(&mut reply, shared, kind, seq, control, 0x7f);
    reply[0] = (request[0] & 0xf0) | kind;
    reply[4] = request[4];
    if kind == PTP_MSG_PDELAY_RESP {
        reply[6] |= 2;
    } else {
        reply[8..16].copy_from_slice(&request[8..16]);
    }
    put_timestamp(&mut reply, timestamp);
    reply[44..].copy_from_slice(&request[20..30]);
    reply
}

fn answer_delay(shared: &Shared, request: &[u8], event: &UdpSocket, general: &UdpSocket) -> bool {
    let received = now_ns();
    let packet = if request[0] & 0xf == PTP_MSG_PDELAY_REQ {
        let response = delay_reply(shared, request, PTP_MSG_PDELAY_RESP, received);
        if event.send_to(&response, shared.peer_event).is_err() {
            return false;
        }
        delay_reply(shared, request, PTP_MSG_PDELAY_FOLLOW_UP, now_ns())
    } else {
        delay_reply(shared, request, PTP_MSG_DELAY_RESP, received)
    };
    general.send_to(&packet, shared.peer_general).is_ok()
}

// Accept requests for the unicast messages we actually serve. Apple may
// bundle several REQUEST_UNICAST_TRANSMISSION TLVs in one Signaling packet.
fn grant_unicast(shared: &Shared, pkt: &[u8], general: &UdpSocket) {
    let Some(mut rest) = pkt.get(44..) else { return };
    let mut grants = Vec::new();
    while rest.len() >= 4 {
        let size = u16::from_be_bytes([rest[2], rest[3]]) as usize;
        let Some(value) = rest.get(4..4 + size) else { return };
        if rest[..2] == [0, 4] && size == 6 {
            let interval = match value[0] >> 4 {
                PTP_MSG_ANNOUNCE => 0,
                PTP_MSG_SYNC => 0xfd,
                PTP_MSG_DELAY_RESP => value[1],
                _ => {
                    rest = &rest[4 + size..];
                    continue;
                }
            };
            grants.extend_from_slice(&[0, 5, 0, 8, value[0], interval]);
            grants.extend_from_slice(&value[2..6]);
            grants.extend_from_slice(&[0, 0]);
        }
        rest = &rest[4 + size..];
    }
    if grants.is_empty() || !rest.is_empty() {
        return;
    }
    let mut reply = vec![0; 44 + grants.len()];
    let seq = u16::from_be_bytes([pkt[30], pkt[31]]);
    fill_common(&mut reply, shared, PTP_MSG_SIGNALING, seq, 5, 0x7f);
    reply[4] = pkt[4];
    reply[34..44].copy_from_slice(&pkt[20..30]);
    reply[44..].copy_from_slice(&grants);
    let _ = general.send_to(&reply, shared.peer_general);
}

fn send_delay_req(shared: &Shared, event_conn: &UdpSocket, seq: u16) {
    let mut pkt = vec![0u8; 44];
    fill_common(&mut pkt, shared, PTP_MSG_DELAY_REQ, seq, 0x00, 0xFD);
    let _ = event_conn.send_to(&pkt, shared.peer_event);
}

fn send_signaling_apple(shared: &Shared, general_conn: &UdpSocket, seq: u16) {
    let tlvs: [u8; 62] = [
        0x00, 0x03, 0x00, 0x16, 0x00, 0x0d, 0x93, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x27, 0x10,
        0x00, 0x00, 0x27, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x0d, 0x93, 0x00, 0x00, 0x05,
        0x00, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x27, 0x10, 0x00, 0x00, 0x27, 0x10, 0x00, 0x00, 0x27, 0x10,
        0x00, 0x00, 0x27, 0x10, 0x00, 0x00, 0x00, 0x00,
    ];
    let mut pkt = vec![0u8; 44 + tlvs.len()];
    fill_common(&mut pkt, shared, PTP_MSG_SIGNALING, seq, 0x05, 0x80);
    pkt[44..].copy_from_slice(&tlvs);
    let _ = general_conn.send_to(&pkt, shared.peer_general);
}

fn send_signaling_interval(shared: &Shared, general_conn: &UdpSocket, seq: u16) {
    let tlv: [u8; 16] = [
        0x00, 0x03, 0x00, 0x0c, 0x00, 0x80, 0xc2, 0x00, 0x00, 0x02, 0x7e, 0x7e, 0x7e, 0x03, 0x00, 0x00,
    ];
    let mut pkt = vec![0u8; 44 + tlv.len()];
    fill_common(&mut pkt, shared, PTP_MSG_SIGNALING, seq, 0x05, 0x80);
    pkt[44..].copy_from_slice(&tlv);
    let _ = general_conn.send_to(&pkt, shared.peer_general);
}

fn serve_until_following(shared: &Shared, event: &UdpSocket, general: &UdpSocket) {
    let mut announce = 1u16;
    let mut sync = 1u16;
    let mut next_announce = Instant::now();
    let mut next_sync = next_announce;
    let mut first = true;
    while !shared.done.load(Ordering::Relaxed) {
        let now = Instant::now();
        let role = {
            let mut role = shared.role.lock().unwrap();
            if role.expire_offer(now) {
                log::info!("Apple TV PTP: no delay probes in 3s, following receiver clock");
                return;
            }
            if matches!(*role, Role::Following) {
                return;
            }
            *role
        };
        if role.offers_clock() {
            if now >= next_announce {
                send_announce(shared, general, announce, true);
                announce = announce.wrapping_add(1);
                next_announce = now + Duration::from_millis(if first { 150 } else { 1000 });
                first = false;
            }
            if now >= next_sync {
                let origin = now_ns();
                send_sync(shared, event, sync);
                send_follow_up(shared, general, sync, origin);
                sync = sync.wrapping_add(1);
                next_sync = now + Duration::from_millis(125);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn send_loop(shared: Arc<Shared>, event_conn: Arc<UdpSocket>, general_conn: Arc<UdpSocket>) {
    if !matches!(*shared.role.lock().unwrap(), Role::Following) {
        serve_until_following(&shared, &event_conn, &general_conn);
        if shared.done.load(Ordering::Relaxed) {
            return;
        }
    }
    let mut signaling_seq: u16 = 0;
    let mut announce_seq: u16 = 1;
    let mut sync_seq: u16 = 1;
    let mut delay_seq: u16 = 0;
    let mut sync_pairs = 0;

    send_signaling_apple(&shared, &general_conn, signaling_seq);
    signaling_seq += 1;
    send_announce(&shared, &general_conn, announce_seq, false);
    announce_seq += 1;

    let start = Instant::now();
    let mut last_announce = start;
    let mut last_signaling = start;
    let mut last_sync = start;
    let mut last_delay = start;

    loop {
        if shared.done.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
        let now = Instant::now();

        if now.duration_since(last_announce) >= Duration::from_secs(1) {
            last_announce = now;
            if announce_seq <= 3 {
                send_announce(&shared, &general_conn, announce_seq, false);
                announce_seq += 1;
            }
        }
        if now.duration_since(last_signaling) >= Duration::from_secs(3) {
            last_signaling = now;
            send_signaling_apple(&shared, &general_conn, signaling_seq);
            signaling_seq = signaling_seq.wrapping_add(1);
        }
        if now.duration_since(last_sync) >= Duration::from_millis(250) {
            last_sync = now;
            if sync_pairs < 2 {
                let origin = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64;
                send_sync(&shared, &event_conn, sync_seq);
                send_follow_up(&shared, &general_conn, sync_seq, origin);
                sync_seq = sync_seq.wrapping_add(1);
                sync_pairs += 1;
            }
        }
        if now.duration_since(last_delay) >= Duration::from_millis(250) {
            last_delay = now;
            if shared.offset_valid.load(Ordering::Relaxed) {
                send_delay_req(&shared, &event_conn, delay_seq);
                delay_seq = delay_seq.wrapping_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: u64 = 0xeebb_2244_aabb_ccdd;

    fn socket() -> UdpSocket {
        let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s
    }

    fn trial() -> (PtpClock, UdpSocket, UdpSocket) {
        let event = socket();
        let general = socket();
        let ports = (event.local_addr().unwrap().port(), general.local_addr().unwrap().port());
        let clock = PtpClock::with_sockets(Ipv4Addr::LOCALHOST, ports, socket(), socket(), Some(ID)).unwrap();
        (clock, event, general)
    }

    fn receive(socket: &UdpSocket, kind: u8) -> Vec<u8> {
        let mut buf = [0; 512];
        for _ in 0..32 {
            let n = socket.recv(&mut buf).unwrap();
            if buf[0] & 15 == kind {
                assert_eq!(u16::from_be_bytes([buf[2], buf[3]]) as usize, n);
                assert_eq!(&buf[20..28], &ID.to_be_bytes());
                return buf[..n].to_vec();
            }
        }
        panic!("missing PTP message {kind}");
    }

    #[test]
    fn tv_probes_select_sender_and_preserve_request_identity() {
        let (clock, event, general) = trial();
        assert!(!clock.ready());
        clock.peers_registered(false);
        let announce = receive(&general, PTP_MSG_ANNOUNCE);
        assert_eq!(announce[47], 128);
        assert_eq!(&announce[53..61], &ID.to_be_bytes());
        let sync = receive(&event, PTP_MSG_SYNC);
        let follow = receive(&general, PTP_MSG_FOLLOW_UP);
        assert_eq!(&sync[30..32], &follow[30..32]);
        assert!(ptp_timestamp_to_ns(&follow[34..44]) > 0);
        assert!(!clock.ready());

        let mut signal = [0; 64];
        fill_common(&mut signal, &clock.shared, PTP_MSG_SIGNALING, 8, 5, 0x7f);
        signal[20..30].fill(9);
        signal[44..].copy_from_slice(&[0, 4, 0, 6, 0xb0, 0, 0, 0, 0, 30, 0, 4, 0, 6, 0, 0xfd, 0, 0, 0, 30]);
        general
            .send_to(&signal, clock.general_conn.local_addr().unwrap())
            .unwrap();
        let grant = receive(&general, PTP_MSG_SIGNALING);
        assert_eq!(&grant[34..44], &[9; 10]);
        assert_eq!(&grant[44..50], &[0, 5, 0, 8, 0xb0, 0]);
        assert_eq!(&grant[56..62], &[0, 5, 0, 8, 0, 0xfd]);

        let mut request = [0; 54];
        fill_common(&mut request, &clock.shared, PTP_MSG_PDELAY_REQ, 77, 5, 0x7f);
        request[20..30].fill(7);
        let target = clock.event_conn.local_addr().unwrap();
        event.send_to(&request, target).unwrap();
        let response = receive(&event, PTP_MSG_PDELAY_RESP);
        assert_eq!(response[6] & 2, 2);
        let follow = receive(&general, PTP_MSG_PDELAY_FOLLOW_UP);
        for packet in [response, follow] {
            assert_eq!(&packet[30..32], &77u16.to_be_bytes());
            assert_eq!(&packet[44..], &[7; 10]);
        }
        request[0] = 0x10 | PTP_MSG_DELAY_REQ;
        request[2..4].copy_from_slice(&44u16.to_be_bytes());
        for seq in [78u16, 79] {
            request[30..32].copy_from_slice(&seq.to_be_bytes());
            event.send_to(&request[..44], target).unwrap();
            let response = receive(&general, PTP_MSG_DELAY_RESP);
            assert_eq!(&response[30..32], &seq.to_be_bytes());
            assert_eq!(&response[44..], &[7; 10]);
        }
        assert!(clock.wait_ready(Duration::from_secs(2)));
        assert_eq!(clock.anchor_after(Duration::ZERO).unwrap().timeline_id, ID);
    }

    #[test]
    fn receiver_preference_skips_the_sender_offer() {
        let (clock, _, _) = trial();
        clock.peers_registered(true);
        assert!(matches!(*clock.shared.role.lock().unwrap(), Role::Following));
        assert!(clock.anchor_after(Duration::ZERO).is_none());
    }

    #[test]
    fn silent_tv_requires_new_announce_and_sync_after_role_change() {
        let (clock, event, general) = trial();
        clock.peers_registered(false);
        let mut announce = [0; 64];
        fill_common(&mut announce, &clock.shared, PTP_MSG_ANNOUNCE, 1, 5, 0);
        announce[53..61].copy_from_slice(&42u64.to_be_bytes());
        let to_general = clock.general_conn.local_addr().unwrap();
        general.send_to(&announce, to_general).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !matches!(*clock.shared.role.lock().unwrap(), Role::Following) {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!clock.ready());
        assert!(!clock.shared.gm_valid.load(Ordering::Relaxed));
        general.send_to(&announce, to_general).unwrap();
        let mut sync = [0; 44];
        fill_common(&mut sync, &clock.shared, PTP_MSG_SYNC, 3, 0, 0xfd);
        put_timestamp(&mut sync, now_ns());
        event.send_to(&sync, clock.event_conn.local_addr().unwrap()).unwrap();
        assert!(clock.wait_ready(Duration::from_secs(1)));
        assert_eq!(clock.anchor_after(Duration::ZERO).unwrap().timeline_id, 42);
    }
}
