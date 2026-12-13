//! USB-C Serial/JTAG carrier for Pocket Link 2 (M5Stack Tab5 `usb_link.c`).
//!
//! The Tab5 exposes the ESP32-P4 USB Serial/JTAG CDC-ACM line (`303a:1001`),
//! carrying both UTF-8 console logs and `F5 50` framed packets with
//! CRC-16/CCITT-FALSE checksums (`docs/POCKET-LINK.md`, "USB-C Serial/JTAG
//! carrier").
//!
//! For each attached Tab5 this module:
//! - probes candidate ports passively (waits for a CRC-valid `HELLO` before
//!   writing any byte so unrelated Espressif boards are never disturbed);
//! - pairs an unpaired device over the cable (`PAIR` with address `127.0.0.1`)
//!   and emits `ATTACH` and the Hub's 64-byte Link 2 beacon every second;
//! - bridges `OPEN`/`DATA`/`CREDIT`/`CLOSE` streams to `127.0.0.1:<link_port>`
//!   with flow-control credit matching the device's USB RX ring.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pocket_hub_store::{DeviceRecord, Store};
use pocket_link::beacon::{self, Beacon};
use pocket_link::consts::PORT as LINK2_PORT;
use pocket_link::text::{is_link_id, new_key};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

use crate::core::epoch_ms;

pub const MAX_PAYLOAD: usize = 2048;
pub const DEFAULT_WINDOW: u32 = 8192;

pub mod pkt {
    pub const HELLO: u8 = 0x01;
    pub const ATTACH: u8 = 0x02;
    pub const OPEN: u8 = 0x10;
    pub const DATA: u8 = 0x11;
    pub const CLOSE: u8 = 0x12;
    pub const CREDIT: u8 = 0x13;
    pub const PAIR: u8 = 0x20;
    pub const BEACON: u8 = 0x21;
}

/// CRC-16/CCITT-FALSE (polynomial 0x1021, initial value `crc`).
pub fn crc16(bytes: &[u8], mut crc: u16) -> u16 {
    for &b in bytes {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

/// Encodes one `F5 50` framed packet. Returns `None` if `payload` exceeds `MAX_PAYLOAD`.
pub fn encode_packet(pkt_type: u8, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > MAX_PAYLOAD {
        return None;
    }
    let len = payload.len() as u16;
    let mut out = Vec::with_capacity(5 + payload.len() + 2);
    out.push(0xF5);
    out.push(0x50);
    out.push(pkt_type);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    let sum = crc16(&out[2..], 0xFFFF);
    out.extend_from_slice(&sum.to_le_bytes());
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub pkt_type: u8,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeState {
    WaitF5,
    Wait50,
    Type,
    Len0,
    Len1,
    Body,
}

/// Streaming demuxer that extracts CRC-valid `F5 50` packets from interleaved
/// UTF-8 console logs.
pub struct Decoder {
    state: DecodeState,
    pkt_type: u8,
    length: usize,
    body: Vec<u8>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self { state: DecodeState::WaitF5, pkt_type: 0, length: 0, body: Vec::with_capacity(MAX_PAYLOAD + 2) }
    }

    pub fn push(&mut self, chunk: &[u8], mut on_packet: impl FnMut(Packet)) {
        for &b in chunk {
            match self.state {
                DecodeState::WaitF5 => {
                    if b == 0xF5 {
                        self.state = DecodeState::Wait50;
                    }
                }
                DecodeState::Wait50 => {
                    self.state = if b == 0x50 {
                        DecodeState::Type
                    } else if b == 0xF5 {
                        DecodeState::Wait50
                    } else {
                        DecodeState::WaitF5
                    };
                }
                DecodeState::Type => {
                    self.pkt_type = b;
                    self.state = DecodeState::Len0;
                }
                DecodeState::Len0 => {
                    self.length = b as usize;
                    self.state = DecodeState::Len1;
                }
                DecodeState::Len1 => {
                    self.length |= (b as usize) << 8;
                    self.body.clear();
                    self.state = if self.length > MAX_PAYLOAD { DecodeState::WaitF5 } else { DecodeState::Body };
                }
                DecodeState::Body => {
                    self.body.push(b);
                    if self.body.len() == self.length + 2 {
                        let head = [self.pkt_type, (self.length & 0xff) as u8, (self.length >> 8) as u8];
                        let computed = crc16(&self.body[..self.length], crc16(&head, 0xFFFF));
                        let wire = u16::from_le_bytes([self.body[self.length], self.body[self.length + 1]]);
                        if wire == computed {
                            on_packet(Packet { pkt_type: self.pkt_type, payload: self.body[..self.length].to_vec() });
                        }
                        self.state = DecodeState::WaitF5;
                    }
                }
            }
        }
    }
}

/// Sink for outgoing framed packets (real serial port or test mock).
trait PacketWriter: Send + Sync + 'static {
    fn write_all(&self, bytes: &[u8]) -> io::Result<()>;
}

struct SerialWriter {
    file: Mutex<File>,
}

impl PacketWriter for SerialWriter {
    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        file.write_all(bytes)
    }
}

/// Opens a CDC-ACM serial port in raw 115200 8N1 mode with `-hupcl` so
/// opening and closing never resets an ESP32-P4 USB Serial/JTAG controller.
fn open_serial(path: &Path) -> io::Result<(File, File)> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC).open(path)?;
    configure_termios(file.as_raw_fd())?;
    let reader = file.try_clone()?;
    Ok((reader, file))
}

fn configure_termios(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: `termios` is initialized by `tcgetattr` before any field access.
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tio) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::cfmakeraw(&mut tio);
        if libc::cfsetispeed(&mut tio, libc::B115200) != 0 || libc::cfsetospeed(&mut tio, libc::B115200) != 0 {
            return Err(io::Error::last_os_error());
        }
        tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
        tio.c_cflag &= !(libc::HUPCL | libc::CRTSCTS);
        tio.c_cc[libc::VMIN] = 1;
        tio.c_cc[libc::VTIME] = 0;
        if libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Candidate Espressif USB Serial/JTAG device paths on Linux and macOS.
pub fn discover_ports() -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let by_id = Path::new("/dev/serial/by-id");
        if let Ok(entries) = fs::read_dir(by_id) {
            let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
            names.sort();
            for name in names {
                let lower = name.to_ascii_lowercase();
                if !lower.contains("espressif") || !lower.contains("usb_jtag") {
                    continue;
                }
                let full = by_id.join(&name);
                if let Ok(real) = fs::canonicalize(&full)
                    && seen.insert(real)
                {
                    out.push(full);
                }
            }
            return out;
        }
        if let Ok(entries) = fs::read_dir("/dev") {
            let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
            names.sort();
            for name in names {
                if name.starts_with("ttyACM") {
                    out.push(PathBuf::from("/dev").join(name));
                }
            }
        }
        out
    }
    #[cfg(target_os = "macos")]
    {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir("/dev") {
            let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
            names.sort();
            for name in names {
                if name.starts_with("cu.usbmodem") {
                    out.push(PathBuf::from("/dev").join(name));
                }
            }
        }
        out
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Vec::new()
    }
}

#[derive(Deserialize)]
struct HelloStatus {
    device: Option<HelloDevice>,
    #[serde(default)]
    paired: Vec<HelloPaired>,
}

#[derive(Deserialize)]
struct HelloDevice {
    id: Option<String>,
    name: Option<String>,
    model: Option<String>,
}

#[derive(Deserialize)]
struct HelloPaired {
    id: Option<String>,
}

struct ActiveTcp {
    conn_id: u8,
    to_tcp: mpsc::Sender<Vec<u8>>,
    credit_tx: mpsc::UnboundedSender<u32>,
    task: tokio::task::JoinHandle<()>,
}

impl ActiveTcp {
    fn abort(self) {
        self.task.abort();
    }
}

/// Runs one port's packet loop until EOF, error, probe timeout, or shutdown.
/// Returns `true` if a Tab5 `usb_link` device was confirmed on this port.
async fn run_port(
    label: String,
    mut rx: mpsc::Receiver<Packet>,
    writer: Arc<dyn PacketWriter>,
    store: Arc<Store>,
    link_port: u16,
    passive_probe: bool,
    mut shutdown: watch::Receiver<bool>,
) -> bool {
    let mut confirmed = !passive_probe;
    let mut last_pair: Option<Instant> = None;
    let mut active: Option<ActiveTcp> = None;

    let send_keepalive = |writer: &Arc<dyn PacketWriter>, store: &Arc<Store>| -> bool {
        if let Some(attach) = encode_packet(pkt::ATTACH, &[])
            && writer.write_all(&attach).is_err()
        {
            return false;
        }
        let beacon = Beacon { port: LINK2_PORT, companion: store.hub_id(), name: store.hub_name() };
        if let Some(raw) = beacon::encode(&beacon)
            && let Some(frame) = encode_packet(pkt::BEACON, &raw)
            && writer.write_all(&frame).is_err()
        {
            return false;
        }
        true
    };

    if confirmed {
        tracing::info!(port = %label, "usb: attached");
        if !send_keepalive(&writer, &store) {
            return true;
        }
    }

    let probe_deadline = tokio::time::sleep(Duration::from_millis(2500));
    tokio::pin!(probe_deadline);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            _ = &mut probe_deadline, if !confirmed => {
                break;
            }
            _ = tick.tick(), if confirmed => {
                if !send_keepalive(&writer, &store) {
                    break;
                }
            }
            maybe = rx.recv() => {
                let Some(packet) = maybe else { break };
                match packet.pkt_type {
                    pkt::HELLO => {
                        let Ok(status) = serde_json::from_slice::<HelloStatus>(&packet.payload) else { continue };
                        let Some(device_id) = status.device.as_ref().and_then(|d| d.id.as_deref()) else { continue };
                        if !is_link_id(device_id) {
                            continue;
                        }
                        if !confirmed {
                            confirmed = true;
                            tracing::info!(port = %label, device = %device_id, "usb: attached Tab5");
                            if !send_keepalive(&writer, &store) {
                                break;
                            }
                        }
                        let hub_id = store.hub_id();
                        let paired_on_device = status.paired.iter().any(|p| p.id.as_deref() == Some(hub_id.as_str()));
                        let existing = store.device(device_id);
                        let need_pair = !paired_on_device || existing.as_ref().is_none_or(|r| r.key.is_empty());
                        let cooled = last_pair.is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
                        if need_pair && cooled {
                            last_pair = Some(Instant::now());
                            let key = existing.as_ref().filter(|r| !r.key.is_empty()).map(|r| r.key.clone()).unwrap_or_else(new_key);
                            let dev_name = status.device.as_ref().and_then(|d| d.name.clone()).filter(|s| !s.is_empty())
                                .or_else(|| existing.as_ref().map(|r| r.name.clone()).filter(|s| !s.is_empty()))
                                .unwrap_or_else(|| "M5Stack Tab5".to_owned());
                            let dev_model = status.device.as_ref().and_then(|d| d.model.clone()).filter(|s| !s.is_empty())
                                .or_else(|| existing.as_ref().map(|r| r.model.clone()).filter(|s| !s.is_empty()))
                                .unwrap_or_else(|| "M5Stack Tab5".to_owned());
                            let record = DeviceRecord {
                                id: device_id.to_owned(),
                                kind: existing.as_ref().map(|r| r.kind.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "tab5".to_owned()),
                                name: dev_name.clone(),
                                model: dev_model,
                                key: key.clone(),
                                target: existing.as_ref().map(|r| r.target.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "tab5-home".to_owned()),
                                host_abi: existing.as_ref().map(|r| r.host_abi).unwrap_or(0),
                                last_address: Some("127.0.0.1".to_owned()),
                                last_seen: Some(epoch_ms()),
                                setup_unconfirmed: false,
                            };
                            if let Err(error) = store.put_device(record) {
                                tracing::warn!(port = %label, device = %device_id, %error, "usb: could not store device record");
                                continue;
                            }
                            let pair_payload = serde_json::json!({
                                "id": hub_id,
                                "key": key,
                                "name": store.hub_name(),
                                "port": LINK2_PORT,
                            })
                            .to_string();
                            tracing::info!(port = %label, device = %device_id, name = %dev_name, "usb: pairing over cable");
                            if let Some(frame) = encode_packet(pkt::PAIR, pair_payload.as_bytes())
                                && writer.write_all(&frame).is_err()
                            {
                                break;
                            }
                            if !send_keepalive(&writer, &store) {
                                break;
                            }
                        }
                    }
                    pkt::OPEN => {
                        if packet.payload.is_empty() {
                            continue;
                        }
                        let conn_id = packet.payload[0];
                        let window = if packet.payload.len() >= 5 {
                            let w = u32::from_le_bytes([packet.payload[1], packet.payload[2], packet.payload[3], packet.payload[4]]);
                            if w > 0 { w } else { DEFAULT_WINDOW }
                        } else {
                            DEFAULT_WINDOW
                        };
                        if let Some(prev) = active.take() {
                            prev.abort();
                        }
                        active = Some(spawn_tcp_bridge(conn_id, window, link_port, writer.clone()));
                    }
                    pkt::DATA => {
                        if packet.payload.len() < 2 {
                            continue;
                        }
                        if let Some(ref conn) = active
                            && conn.conn_id == packet.payload[0]
                            && conn.to_tcp.send(packet.payload[1..].to_vec()).await.is_err()
                            && let Some(prev) = active.take()
                        {
                            prev.abort();
                        }
                    }
                    pkt::CREDIT => {
                        if packet.payload.len() < 5 {
                            continue;
                        }
                        if let Some(ref conn) = active
                            && conn.conn_id == packet.payload[0]
                        {
                            let grant = u32::from_le_bytes([packet.payload[1], packet.payload[2], packet.payload[3], packet.payload[4]]);
                            let _ = conn.credit_tx.send(grant);
                        }
                    }
                    pkt::CLOSE => {
                        if let Some(&id) = packet.payload.first()
                            && active.as_ref().is_some_and(|c| c.conn_id == id)
                            && let Some(prev) = active.take()
                        {
                            prev.abort();
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(prev) = active.take() {
        prev.abort();
    }
    if confirmed {
        tracing::info!(port = %label, "usb: detached");
    }
    confirmed
}

fn spawn_tcp_bridge(conn_id: u8, initial_window: u32, link_port: u16, writer: Arc<dyn PacketWriter>) -> ActiveTcp {
    let (to_tcp_tx, mut to_tcp_rx) = mpsc::channel::<Vec<u8>>(64);
    let (credit_tx, mut credit_rx) = mpsc::unbounded_channel::<u32>();

    let task = tokio::spawn(async move {
        let Ok(stream) = TcpStream::connect(("127.0.0.1", link_port)).await else {
            if let Some(close) = encode_packet(pkt::CLOSE, &[conn_id]) {
                let _ = writer.write_all(&close);
            }
            return;
        };
        let _ = stream.set_nodelay(true);
        let (mut tcp_read, mut tcp_write) = stream.into_split();

        let write_loop = async {
            while let Some(chunk) = to_tcp_rx.recv().await {
                if tcp_write.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        };

        let read_loop = async {
            let mut credit = initial_window as usize;
            let mut buf = vec![0u8; MAX_PAYLOAD - 1];
            loop {
                while credit == 0 {
                    match credit_rx.recv().await {
                        Some(grant) => credit = credit.saturating_add(grant as usize),
                        None => return,
                    }
                }
                while let Ok(grant) = credit_rx.try_recv() {
                    credit = credit.saturating_add(grant as usize);
                }
                let want = credit.min(MAX_PAYLOAD - 1);
                match tcp_read.read(&mut buf[..want]).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut body = Vec::with_capacity(1 + n);
                        body.push(conn_id);
                        body.extend_from_slice(&buf[..n]);
                        let Some(frame) = encode_packet(pkt::DATA, &body) else { break };
                        let w = writer.clone();
                        let res = tokio::task::spawn_blocking(move || w.write_all(&frame)).await;
                        if !matches!(res, Ok(Ok(()))) {
                            break;
                        }
                        credit -= n;
                    }
                }
            }
        };

        tokio::select! {
            _ = write_loop => {}
            _ = read_loop => {}
        }
        if let Some(close) = encode_packet(pkt::CLOSE, &[conn_id]) {
            let _ = writer.write_all(&close);
        }
    });

    ActiveTcp { conn_id, to_tcp: to_tcp_tx, credit_tx, task }
}

/// Spawns a blocking thread reading from `reader` with `poll(2)` so it stops
/// promptly when `stop` becomes true or the USB cable is unplugged.
fn spawn_serial_reader(mut reader: File, tx: mpsc::Sender<Packet>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let fd = reader.as_raw_fd();
        let mut decoder = Decoder::new();
        let mut chunk = [0u8; 512];
        while !stop.load(Ordering::Relaxed) {
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: single valid pollfd struct for a descriptor owned by `reader`.
            let rc = unsafe { libc::poll(&mut pfd, 1, 150) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if rc == 0 {
                continue;
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                break;
            }
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut closed = false;
                    decoder.push(&chunk[..n], |pkt| {
                        if tx.blocking_send(pkt).is_err() {
                            closed = true;
                        }
                    });
                    if closed {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

/// Background watcher task: discovers Tab5 USB-C Serial/JTAG ports and bridges
/// them to `127.0.0.1:<link_port>` until `shutdown` fires.
pub async fn watch(store: Arc<Store>, link_port: u16, explicit_ports: Vec<PathBuf>, mut shutdown: watch::Receiver<bool>) {
    let active: Arc<Mutex<HashMap<PathBuf, Arc<AtomicBool>>>> = Arc::new(Mutex::new(HashMap::new()));
    let backoff: Arc<Mutex<HashMap<PathBuf, Instant>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut scan = tokio::time::interval(Duration::from_secs(2));
    scan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            _ = scan.tick() => {
                let mut candidates: Vec<(PathBuf, bool)> = explicit_ports.iter().filter(|p| p.exists()).map(|p| (p.clone(), false)).collect();
                if explicit_ports.is_empty() {
                    for path in discover_ports() {
                        candidates.push((path, true));
                    }
                }
                let now = Instant::now();
                for (path, passive_probe) in candidates {
                    let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if active.lock().unwrap().contains_key(&key) {
                        continue;
                    }
                    if backoff.lock().unwrap().get(&key).is_some_and(|&until| until > now) {
                        continue;
                    }
                    let Ok((reader, writer_file)) = open_serial(&path) else {
                        backoff.lock().unwrap().insert(key, now + Duration::from_secs(5));
                        continue;
                    };
                    let stop = Arc::new(AtomicBool::new(false));
                    active.lock().unwrap().insert(key.clone(), stop.clone());
                    let (tx, rx) = mpsc::channel::<Packet>(128);
                    let reader_thread = spawn_serial_reader(reader, tx, stop.clone());
                    let writer: Arc<dyn PacketWriter> = Arc::new(SerialWriter { file: Mutex::new(writer_file) });
                    let store_c = store.clone();
                    let active_c = active.clone();
                    let backoff_c = backoff.clone();
                    let shutdown_c = shutdown.clone();
                    let label = path.display().to_string();
                    tokio::spawn(async move {
                        let confirmed = run_port(label, rx, writer, store_c, link_port, passive_probe, shutdown_c).await;
                        stop.store(true, Ordering::Relaxed);
                        let _ = tokio::task::spawn_blocking(move || reader_thread.join()).await;
                        active_c.lock().unwrap().remove(&key);
                        let delay = if confirmed { Duration::from_secs(2) } else { Duration::from_secs(15) };
                        backoff_c.lock().unwrap().insert(key, Instant::now() + delay);
                    });
                }
            }
        }
    }

    for stop in active.lock().unwrap().values() {
        stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    struct MockWriter {
        written: Mutex<Vec<Vec<u8>>>,
    }

    impl MockWriter {
        fn new() -> Self {
            Self { written: Mutex::new(Vec::new()) }
        }
        fn decoded(&self) -> Vec<Packet> {
            let mut dec = Decoder::new();
            let mut out = Vec::new();
            for chunk in self.written.lock().unwrap().iter() {
                dec.push(chunk, |p| out.push(p));
            }
            out
        }
    }

    impl PacketWriter for MockWriter {
        fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
            self.written.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }
    }

    #[test]
    fn demuxes_packets_from_interleaved_logs_and_rejects_bad_crc() {
        let log1 = b"I (1234) pocketjs_tab5: booted in 889.5 ms\r\n";
        let pkt = encode_packet(pkt::HELLO, br#"{"state":"unpaired"}"#).unwrap();
        let mut bad = encode_packet(pkt::ATTACH, &[]).unwrap();
        *bad.last_mut().unwrap() ^= 0xFF;
        let log2 = b"W (1235) wifi: disconnected\r\n";

        let mut wire = Vec::new();
        wire.extend_from_slice(log1);
        wire.extend_from_slice(&pkt);
        wire.extend_from_slice(&bad);
        wire.extend_from_slice(log2);

        let mut dec = Decoder::new();
        let mut out = Vec::new();
        for piece in wire.chunks(5) {
            dec.push(piece, |p| out.push(p));
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].pkt_type, pkt::HELLO);
        assert_eq!(out[0].payload, br#"{"state":"unpaired"}"#);
    }

    #[tokio::test]
    async fn passive_probe_auto_pairs_and_bridges_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let link_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 256];
                if let Ok(n) = sock.read(&mut buf).await
                    && n > 0
                {
                    let _ = sock.write_all(&buf[..n]).await;
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open_named(tmp.path(), Some("omarchy-laptop")).unwrap());
        let writer = Arc::new(MockWriter::new());
        let (tx, rx) = mpsc::channel::<Packet>(32);
        let (stop_tx, stop_rx) = watch::channel(false);

        let port_task = tokio::spawn(run_port("mock".into(), rx, writer.clone(), store.clone(), link_port, true, stop_rx));

        // Passive probe writes nothing before HELLO.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(writer.written.lock().unwrap().is_empty());

        let device_id = "fedcba9876543210";
        let hello = serde_json::json!({
            "state": "unpaired",
            "device": { "id": device_id, "name": "M5Stack Tab5", "model": "M5Stack Tab5" },
            "paired": []
        })
        .to_string();
        tx.send(Packet { pkt_type: pkt::HELLO, payload: hello.into_bytes() }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let rec = store.device(device_id).expect("device stored");
        assert_eq!(rec.kind, "tab5");
        assert_eq!(rec.key.len(), 64);

        let sent = writer.decoded();
        assert!(sent.iter().any(|p| p.pkt_type == pkt::ATTACH));
        assert!(sent.iter().any(|p| p.pkt_type == pkt::BEACON));
        let pair_pkt = sent.iter().find(|p| p.pkt_type == pkt::PAIR).expect("PAIR emitted");
        let pair_json: serde_json::Value = serde_json::from_slice(&pair_pkt.payload).unwrap();
        assert_eq!(pair_json["id"], store.hub_id());
        assert_eq!(pair_json["key"], rec.key);
        assert_eq!(pair_json["name"], "omarchy-laptop");

        // Open TCP stream 1 and send payload; expect echoed DATA back.
        let mut open = vec![1u8];
        open.extend_from_slice(&8192u32.to_le_bytes());
        tx.send(Packet { pkt_type: pkt::OPEN, payload: open }).await.unwrap();
        let mut data = vec![1u8];
        data.extend_from_slice(b"hello-pocket-hub-usb");
        tx.send(Packet { pkt_type: pkt::DATA, payload: data }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;

        let echoed = writer.decoded().into_iter().find(|p| p.pkt_type == pkt::DATA).expect("echo DATA");
        assert_eq!(echoed.payload[0], 1);
        assert_eq!(&echoed.payload[1..], b"hello-pocket-hub-usb");

        let _ = stop_tx.send(true);
        assert!(port_task.await.unwrap());
    }
}
