//! uTP Socket Implementation
//!
//! This module implements a single uTP connection with reliable,
//! ordered delivery over UDP (BEP 29).
//!
//! # Architecture
//!
//! Each socket owns a background **driver task** that processes every
//! incoming packet (delivered by the [`UtpMux`]), sends ACKs, runs the
//! retransmission timer, and feeds delay samples into the LEDBAT congestion
//! controller. `read()`/`write_all()` only interact with shared state and a
//! [`Notify`], so writes make progress while nobody is reading and vice
//! versa — the failure mode of the previous design, where ACKs were only
//! processed inside `read()`.
//!
//! Dropping the socket closes the connection; the driver stays behind for up
//! to [`LINGER_TIMEOUT`] until the peer has acknowledged everything written.
//!
//! # Connection IDs (BEP 29)
//!
//! The initiator picks `conn_id_recv = C` (random) and `conn_id_send =
//! C + 1`. The SYN carries `C`; every later packet a side sends carries its
//! own `conn_id_send`. The accepting side therefore uses `conn_id_recv =
//! C + 1`, `conn_id_send = C`.
//!
//! [`UtpMux`]: super::multiplexer::UtpMux

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokio::time::{timeout, timeout_at};

use super::congestion::LedbatController;
use super::congestion::{MSS, NO_DELAY_SAMPLE};
use super::packet::{
    timestamp_us, Packet, PacketType, SelectiveAck, HEADER_SIZE, MAX_PAYLOAD_SIZE,
};
use super::state::{ConnectionState, ConnectionStats, PendingPacket};

/// Maximum number of timeouts in a row before giving up
const MAX_TIMEOUTS: u32 = 8;

/// Receive buffer size
const RECV_BUFFER_SIZE: usize = 1024 * 1024; // 1MB

/// Maximum out-of-order packets to buffer
const MAX_OOO_PACKETS: usize = 1024;

/// Driver tick interval (retransmit checks, delayed ACKs)
const DRIVER_TICK: Duration = Duration::from_millis(50);

/// Overall inactivity timeout for a blocked write
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// A packet is lost once this many packets sent after it have been
/// acknowledged (BEP 29); fewer may be mere reordering
const LOSS_THRESHOLD: u32 = 3;

/// How long a dropped socket keeps retransmitting what the peer has not
/// acknowledged yet
const LINGER_TIMEOUT: Duration = Duration::from_secs(10);

/// uTP socket configuration
#[derive(Debug, Clone)]
pub struct UtpConfig {
    /// Enable selective ACK extension
    pub enable_sack: bool,

    /// Maximum window size (bytes)
    pub max_window_size: u32,

    /// Initial receive window (bytes)
    pub recv_window: u32,

    /// LEDBAT target delay in microseconds
    pub target_delay_us: u32,
}

impl Default for UtpConfig {
    fn default() -> Self {
        Self {
            enable_sack: true,
            max_window_size: 1024 * 1024,
            recv_window: 1024 * 1024,
            target_delay_us: super::congestion::TARGET_DELAY_US,
        }
    }
}

/// Channel for sending packets to the multiplexer
pub type PacketSender = mpsc::Sender<(Vec<u8>, SocketAddr)>;

/// Channel for receiving packets from the multiplexer
pub type PacketReceiver = mpsc::Receiver<Packet>;

/// Internal state for a uTP socket
pub struct UtpSocketInner {
    /// Remote peer address
    pub remote_addr: SocketAddr,

    /// Connection ID for sending (remote expects this)
    pub send_conn_id: u16,

    /// Connection ID for receiving (we expect this)
    pub recv_conn_id: u16,

    /// Current connection state
    pub state: ConnectionState,

    /// Our sequence number (next to send)
    pub seq_nr: u16,

    /// The first sequence number we used, which our SYN-ACK announces
    initial_seq_nr: u16,

    /// Their last in-order sequence number (what we acknowledge)
    pub ack_nr: u16,

    /// Last ACK value we sent (to detect when a new ACK is due)
    pub last_ack_sent: u16,

    /// Last receive window we advertised (to detect when the reader has
    /// drained enough to announce a larger one)
    last_window_sent: u32,

    /// Congestion controller
    pub congestion: LedbatController,

    /// Last sequence number in use when the window was last halved for a
    /// loss. Losses up to here belong to that same event.
    recovery_end: u16,

    /// Lost packets to send again, oldest first. Entries acknowledged after
    /// all are skipped.
    resend_queue: VecDeque<u16>,

    /// Timeouts since the peer last acknowledged something new
    timeouts_in_a_row: u32,

    /// Packets awaiting acknowledgment
    pub pending_packets: BTreeMap<u16, PendingPacket>,

    /// Out-of-order received packets
    pub ooo_packets: BTreeMap<u16, Vec<u8>>,

    /// Receive buffer (ordered data ready for reading)
    pub recv_buffer: VecDeque<u8>,

    /// Receive window size we advertise
    pub recv_window: u32,

    /// Remote's advertised window size
    pub remote_window: u32,

    /// Last computed "their timestamp minus ours" to echo back as
    /// timestamp_diff_us — the peer's LEDBAT needs it, as ours needs theirs
    pub reply_micro: u32,

    /// FIN seq observed but not yet reached in order
    pub pending_fin: Option<u16>,

    /// Time of last received packet
    pub last_recv_time: Instant,

    /// Time of last sent packet
    pub last_send_time: Instant,

    /// Connection statistics
    pub stats: ConnectionStats,

    /// Configuration
    pub config: UtpConfig,

    /// Channel to send packets
    pub packet_tx: PacketSender,

    /// FIN received from peer (and reached in order)
    pub fin_received: bool,

    /// FIN sent to peer
    pub fin_sent: bool,
}

impl UtpSocketInner {
    /// Create a new socket for an outgoing connection.
    ///
    /// `conn_id` is our receive ID (the SYN carries it); we send with
    /// `conn_id + 1`.
    pub fn new_outgoing(
        remote_addr: SocketAddr,
        conn_id: u16,
        packet_tx: PacketSender,
        config: UtpConfig,
    ) -> Self {
        Self::new(
            remote_addr,
            conn_id.wrapping_add(1),
            conn_id,
            ConnectionState::Idle,
            1,
            0,
            packet_tx,
            config,
        )
    }

    /// Create a new socket for an incoming connection.
    ///
    /// `syn_conn_id` is the connection ID carried by the SYN (the
    /// initiator's receive ID): we send with it and receive on it + 1.
    pub fn new_incoming(
        remote_addr: SocketAddr,
        syn_conn_id: u16,
        peer_seq_nr: u16,
        packet_tx: PacketSender,
        config: UtpConfig,
    ) -> Self {
        Self::new(
            remote_addr,
            syn_conn_id,
            syn_conn_id.wrapping_add(1),
            ConnectionState::SynRecv,
            rand::random::<u16>().max(1),
            peer_seq_nr,
            packet_tx,
            config,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        remote_addr: SocketAddr,
        send_conn_id: u16,
        recv_conn_id: u16,
        state: ConnectionState,
        seq_nr: u16,
        ack_nr: u16,
        packet_tx: PacketSender,
        config: UtpConfig,
    ) -> Self {
        let now = Instant::now();
        let mut congestion = LedbatController::new();
        congestion.set_params(config.max_window_size, config.target_delay_us);
        Self {
            remote_addr,
            send_conn_id,
            recv_conn_id,
            state,
            seq_nr,
            initial_seq_nr: seq_nr,
            ack_nr,
            last_ack_sent: ack_nr,
            last_window_sent: config.recv_window,
            congestion,
            recovery_end: seq_nr.wrapping_sub(1),
            resend_queue: VecDeque::new(),
            timeouts_in_a_row: 0,
            pending_packets: BTreeMap::new(),
            ooo_packets: BTreeMap::new(),
            recv_buffer: VecDeque::with_capacity(RECV_BUFFER_SIZE),
            recv_window: config.recv_window,
            // Optimistic until the peer's first packet tells us its window;
            // send_data still clamps to the congestion window.
            remote_window: 64 * 1024,
            reply_micro: NO_DELAY_SAMPLE,
            pending_fin: None,
            last_recv_time: now,
            last_send_time: now,
            stats: ConnectionStats::new(),
            config,
            packet_tx,
            fin_received: false,
            fin_sent: false,
        }
    }

    /// Start the connection (send SYN)
    pub async fn connect(&mut self) -> io::Result<()> {
        if self.state != ConnectionState::Idle {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Connection already started",
            ));
        }

        self.state = ConnectionState::SynSent;
        let pkt = self.build_packet(PacketType::Syn, Vec::new());
        self.send_packet(pkt).await
    }

    /// Accept an incoming connection (send SYN-ACK)
    pub async fn accept(&mut self) -> io::Result<()> {
        if self.state != ConnectionState::SynRecv {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "No incoming connection to accept",
            ));
        }

        let pkt = self.build_packet(PacketType::State, Vec::new());
        self.send_packet_direct(pkt).await?;
        self.state = ConnectionState::Connected;
        Ok(())
    }

    /// Process a received packet
    pub async fn process_packet(&mut self, pkt: Packet) -> io::Result<()> {
        if pkt.is_reset()
            && pkt.connection_id != self.send_conn_id
            && pkt.connection_id != self.recv_conn_id
        {
            // Meant for a connection with a neighboring ID
            return Ok(());
        }

        self.last_recv_time = Instant::now();
        if pkt.wnd_size > 0 || pkt.is_state() || pkt.is_data() {
            let was_closed = self.remote_window < MSS;
            self.remote_window = pkt.wnd_size;
            if was_closed && self.remote_window >= MSS {
                // What we sent meanwhile was dropped for lack of room, not
                // by the network: do not wait out the backed-off RTO.
                self.congestion.reset_backoff();
            }
        }
        self.stats.packets_received += 1;

        // Echo material for the peer's LEDBAT: our current clock minus the
        // packet's send timestamp.
        if pkt.timestamp_us != 0 {
            self.reply_micro = timestamp_us().wrapping_sub(pkt.timestamp_us);
        }

        match self.state {
            ConnectionState::SynSent => {
                // Expecting SYN-ACK (STATE packet acking our SYN)
                if pkt.is_state() {
                    // The STATE's seq_nr is the peer's *next* data sequence
                    // number; nothing has been received yet, so our ack_nr
                    // must be one less or the first data packet is dropped
                    // as a duplicate.
                    self.ack_nr = pkt.seq_nr.wrapping_sub(1);
                    self.last_ack_sent = self.ack_nr;
                    self.process_acks(
                        pkt.ack_nr,
                        pkt.selective_ack.as_ref(),
                        pkt.timestamp_diff_us,
                    );
                    self.state = ConnectionState::Connected;
                } else if pkt.is_reset() {
                    self.state = ConnectionState::Reset;
                }
            }

            ConnectionState::Connected | ConnectionState::FinSent => {
                if pkt.is_reset() {
                    self.state = ConnectionState::Reset;
                    return Ok(());
                }

                if pkt.is_syn() {
                    // Retransmitted SYN (our SYN-ACK was lost): re-ack it.
                    // The peer takes this seq_nr for that of our first data
                    // packet, which may have been sent already.
                    let mut ack = self.build_packet(PacketType::State, Vec::new());
                    ack.seq_nr = self.initial_seq_nr;
                    self.send_packet_direct(ack).await?;
                    return Ok(());
                }

                // Process ACKs
                self.process_acks(
                    pkt.ack_nr,
                    pkt.selective_ack.as_ref(),
                    pkt.timestamp_diff_us,
                );
                let found = self.detect_losses();
                self.resend_lost(found).await?;

                // Process data
                let is_data = pkt.is_data();
                let is_fin = pkt.is_fin();
                let seq_nr = pkt.seq_nr;
                let had_payload = !pkt.payload.is_empty();
                if (is_data || is_fin) && had_payload {
                    self.receive_data(seq_nr, pkt.payload)?;
                }

                if is_fin {
                    // A FIN is ordered like data: it only takes effect once
                    // every sequence number before it has been received.
                    if had_payload {
                        // Without its payload (no room for it) the FIN must
                        // not be acknowledged either.
                        if seq_nr == self.ack_nr || self.ooo_packets.contains_key(&seq_nr) {
                            self.pending_fin = Some(seq_nr);
                        }
                    } else if seq_nr == self.ack_nr.wrapping_add(1) {
                        self.ack_nr = seq_nr;
                        self.fin_received = true;
                    } else {
                        self.pending_fin = Some(seq_nr);
                    }
                }

                // A buffered FIN becomes effective once in order
                if let Some(fin_seq) = self.pending_fin {
                    if fin_seq == self.ack_nr.wrapping_add(1) || fin_seq == self.ack_nr {
                        if fin_seq == self.ack_nr.wrapping_add(1) {
                            self.ack_nr = fin_seq;
                        }
                        self.fin_received = true;
                        self.pending_fin = None;
                    }
                }

                if self.fin_received {
                    // ACK the FIN promptly
                    let ack = self.build_packet(PacketType::State, Vec::new());
                    self.send_packet_direct(ack).await?;
                    // Done only once the peer has everything we sent
                    self.state = if self.fin_sent && self.pending_packets.is_empty() {
                        ConnectionState::Closed
                    } else {
                        ConnectionState::Closing
                    };
                }

                if is_data && self.state.can_receive_data() {
                    // Re-ack duplicates when an earlier ACK was lost, and
                    // report SACK gaps even if the cumulative ACK is unchanged.
                    let ack = self.build_packet(PacketType::State, Vec::new());
                    self.send_packet_direct(ack).await?;
                }

                // Our FIN fully acknowledged?
                if self.fin_sent
                    && self.state == ConnectionState::FinSent
                    && self.pending_packets.is_empty()
                {
                    self.state = if self.fin_received {
                        ConnectionState::Closed
                    } else {
                        // Keep the socket alive to re-ack until dropped
                        ConnectionState::FinSent
                    };
                }
            }

            ConnectionState::Closing => {
                if pkt.is_reset() {
                    self.state = ConnectionState::Reset;
                    return Ok(());
                }
                self.process_acks(
                    pkt.ack_nr,
                    pkt.selective_ack.as_ref(),
                    pkt.timestamp_diff_us,
                );
                let found = self.detect_losses();
                self.resend_lost(found).await?;
                if pkt.is_data() || pkt.is_fin() {
                    // Retransmitted because our ACK was lost
                    let ack = self.build_packet(PacketType::State, Vec::new());
                    self.send_packet_direct(ack).await?;
                }
                if self.pending_packets.is_empty() && self.fin_sent {
                    self.state = ConnectionState::Closed;
                }
            }

            _ => {}
        }

        Ok(())
    }

    /// Process acknowledgments; `delay_us` is the packet's timestamp_diff —
    /// the peer's measurement of our one-way delay, i.e. our LEDBAT input.
    fn process_acks(&mut self, ack_nr: u16, sack: Option<&SelectiveAck>, delay_us: u32) {
        // Remove all packets up to and including ack_nr
        let to_remove: Vec<u16> = self
            .pending_packets
            .keys()
            .copied()
            .filter(|&seq| seq_before_eq(seq, ack_nr))
            .collect();

        // If a packet had to be sent again, the others were held up behind
        // it, and that wait is not the path's round trip time.
        let sample_rtt = to_remove
            .iter()
            .all(|seq| self.pending_packets[seq].retransmits == 0);
        for seq in to_remove {
            self.packet_acked(seq, delay_us, sample_rtt);
        }
        // Keeps the distance to new packets small enough to compare them.
        if seq_after(ack_nr, self.recovery_end) {
            self.recovery_end = ack_nr;
        }

        // Process selective ACKs
        let Some(sack) = sack else { return };
        let mut newly_acked = Vec::new(); // in sending order
                                          // SACK bitmap starts at ack_nr + 2
        for i in 0..sack.bitmask.len() * 8 {
            if sack.is_acked(i as u16) {
                let seq = ack_nr.wrapping_add(2).wrapping_add(i as u16);
                if self.packet_acked(seq, delay_us, true) {
                    newly_acked.push(seq);
                }
            }
        }
        if !newly_acked.is_empty() {
            for pending in self.pending_packets.values_mut() {
                let earlier =
                    newly_acked.partition_point(|&seq| seq_after(pending.sent_before, seq));
                pending.acked_after += (newly_acked.len() - earlier) as u32;
            }
        }
    }

    /// The peer has packet `seq`. `sample_rtt` tells whether the time that
    /// took says something about the path. Returns `false` if it is no news.
    fn packet_acked(&mut self, seq: u16, delay_us: u32, sample_rtt: bool) -> bool {
        let Some(pkt) = self.pending_packets.remove(&seq) else {
            return false;
        };
        // Only un-retransmitted packets give clean RTT samples (Karn's
        // algorithm).
        let rtt = (sample_rtt && pkt.retransmits == 0)
            .then(|| pkt.first_sent.elapsed().as_micros() as u32);
        if pkt.lost {
            // It was in flight all along
            self.congestion.on_send(pkt.size);
        }
        self.congestion.on_ack(pkt.size, delay_us, rtt);
        self.timeouts_in_a_row = 0;
        true
    }

    /// Find the packets that acknowledgments of later ones show to be lost,
    /// instead of waiting for them to time out. Returns whether there are any.
    fn detect_losses(&mut self) -> bool {
        let min_age = self.congestion.reordering_timeout();
        let lost: Vec<u16> = self
            .pending_packets
            .values()
            .filter(|pkt| {
                !pkt.lost && pkt.acked_after >= LOSS_THRESHOLD && pkt.last_sent.elapsed() >= min_age
            })
            .map(|pkt| pkt.seq_nr)
            .collect();
        if lost.is_empty() {
            return false;
        }

        // Losses from one window are one sign of congestion.
        if lost.iter().any(|&seq| {
            let sent_last = self.pending_packets[&seq].sent_before.wrapping_sub(1);
            seq_after(sent_last, self.recovery_end)
        }) {
            self.congestion.on_packet_lost();
            self.recovery_end = self.seq_nr.wrapping_sub(1);
        }
        self.mark_lost(lost);
        true
    }

    /// Take packets out of flight and queue them for sending again.
    fn mark_lost(&mut self, lost: Vec<u16>) {
        for seq in lost {
            if let Some(pkt) = self.pending_packets.get_mut(&seq) {
                pkt.lost = true;
                self.congestion.on_left_flight(pkt.size);
                self.stats.packets_lost += 1;
                self.resend_queue.push_back(seq);
            }
        }
        let next = self.seq_nr;
        self.resend_queue
            .make_contiguous()
            .sort_by_key(|seq| seq.wrapping_sub(next));
    }

    /// Whether the congestion window and the peer's receive window have room
    /// for a packet of `size` bytes.
    fn may_send(&self, size: u32) -> bool {
        // The whole packet has to fit the peer's window, or it is dropped on
        // arrival. With nothing in flight one packet goes out regardless, as
        // a probe: the update that reopens a closed window can get lost.
        let in_flight = self.congestion.bytes_in_flight();
        self.congestion.can_send()
            && (in_flight == 0 || in_flight.saturating_add(size) <= self.remote_window)
    }

    /// Send lost packets again as far as the windows allow, but at least one
    /// if `now`. Sending all of them at once would overflow the buffer that
    /// dropped them once more.
    async fn resend_lost(&mut self, mut now: bool) -> io::Result<()> {
        while let Some(&seq) = self.resend_queue.front() {
            match self.pending_packets.get(&seq) {
                Some(pkt) if pkt.lost => {
                    if !now && !self.may_send(pkt.size) {
                        break;
                    }
                    now = false;
                    self.resend_queue.pop_front();
                    self.resend(seq).await?;
                }
                _ => {
                    self.resend_queue.pop_front();
                }
            }
        }
        Ok(())
    }

    /// Send a lost packet again.
    async fn resend(&mut self, seq: u16) -> io::Result<()> {
        let next_seq_nr = self.seq_nr;
        let Some(pending) = self.pending_packets.get_mut(&seq) else {
            return Ok(());
        };
        // Recorded first: if the caller is cancelled while the channel is
        // full, the packet times out and is sent later.
        pending.mark_retransmit(next_seq_nr);
        self.congestion.on_send(pending.size);
        self.stats.retransmits += 1;

        // Rebuild the packet as its ORIGINAL type (a retransmitted FIN
        // must stay a FIN, a SYN a SYN) with fresh timestamps/ack.
        let conn_id = if pending.packet_type == PacketType::Syn {
            self.recv_conn_id
        } else {
            self.send_conn_id
        };
        let mut pkt = Packet::new(pending.packet_type, conn_id, seq, self.ack_nr)
            .with_timestamps(timestamp_us(), self.reply_micro);
        pkt.payload = pending.payload.clone();
        let pkt = pkt.with_window(self.available_recv_window());

        self.send_packet_direct(pkt).await
    }

    /// Bytes currently held for the reader: ordered data plus buffered
    /// out-of-order packets. Everything the peer may still send fits in
    /// `recv_window` minus this.
    fn buffered_bytes(&self) -> usize {
        self.recv_buffer.len() + self.ooo_packets.values().map(Vec::len).sum::<usize>()
    }

    /// Whether a payload of `len` bytes still fits in our receive window.
    ///
    /// A peer that ignores the window we advertise (or spoofs sequence
    /// numbers) could otherwise grow `ooo_packets` without bound.
    fn fits_recv_window(&self, len: usize) -> bool {
        self.buffered_bytes().saturating_add(len) <= self.recv_window as usize
    }

    /// Receive data into buffer, handling out-of-order
    fn receive_data(&mut self, seq_nr: u16, payload: Vec<u8>) -> io::Result<()> {
        let expected = self.ack_nr.wrapping_add(1);

        if seq_nr == expected {
            // Out-of-order data does not count here: it only becomes readable
            // through this packet, so it would never make room for it.
            // Memory stays bounded by twice the window.
            if self.recv_buffer.len().saturating_add(payload.len()) > self.recv_window as usize {
                // Window overrun: drop without advancing ack_nr so the peer
                // retransmits once the reader has drained the buffer.
                tracing::trace!(
                    "uTP recv window full ({} buffered, {} window); dropping seq {}",
                    self.recv_buffer.len(),
                    self.recv_window,
                    seq_nr
                );
                return Ok(());
            }

            // In-order packet
            self.stats.bytes_received += payload.len() as u64;
            self.recv_buffer.extend(&payload);
            self.ack_nr = seq_nr;

            // Deliver any buffered out-of-order packets
            loop {
                let next = self.ack_nr.wrapping_add(1);
                if let Some(data) = self.ooo_packets.remove(&next) {
                    self.stats.bytes_received += data.len() as u64;
                    self.recv_buffer.extend(&data);
                    self.ack_nr = next;
                } else {
                    break;
                }
            }
        } else if seq_after(seq_nr, expected)
            && self.ooo_packets.len() < MAX_OOO_PACKETS
            && self.fits_recv_window(payload.len())
        {
            // Out-of-order packet - buffer it (bounded by count and window)
            self.ooo_packets.insert(seq_nr, payload);
        }
        // Else: duplicate or too old, ignore (the ACK we send re-informs)

        Ok(())
    }

    /// Send data (returns amount actually queued)
    pub async fn send_data(&mut self, data: &[u8]) -> io::Result<usize> {
        if !self.state.can_send_data() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Cannot send in current state",
            ));
        }

        // The peer can use nothing new before it has what was lost.
        self.resend_lost(false).await?;
        if !self.resend_queue.is_empty() {
            return Ok(0);
        }

        let mut sent = 0;

        while sent < data.len() {
            let end = (sent + MAX_PAYLOAD_SIZE).min(data.len());
            if !self.may_send((HEADER_SIZE + end - sent) as u32) {
                break;
            }
            let chunk = data[sent..end].to_vec();

            let pkt = self.build_packet(PacketType::Data, chunk);
            self.send_packet(pkt).await?;
            sent = end;
        }

        Ok(sent)
    }

    /// Read data from receive buffer
    pub fn read_data(&mut self, buf: &mut [u8]) -> usize {
        let len = buf.len().min(self.recv_buffer.len());
        for (i, byte) in self.recv_buffer.drain(..len).enumerate() {
            buf[i] = byte;
        }
        len
    }

    /// Send a FIN to close the connection
    pub async fn close(&mut self) -> io::Result<()> {
        if self.state == ConnectionState::Connected {
            self.fin_sent = true;
            self.state = ConnectionState::FinSent;
            let pkt = self.build_packet(PacketType::Fin, Vec::new());
            self.send_packet(pkt).await?;
        } else if self.state == ConnectionState::Closing && !self.fin_sent {
            self.fin_sent = true;
            let pkt = self.build_packet(PacketType::Fin, Vec::new());
            self.send_packet(pkt).await?;
        }
        Ok(())
    }

    /// Build a packet with current state
    fn build_packet(&mut self, pkt_type: PacketType, payload: Vec<u8>) -> Packet {
        // BEP 29: the SYN carries the receive ID; everything else the send ID
        let conn_id = if pkt_type == PacketType::Syn {
            self.recv_conn_id
        } else {
            self.send_conn_id
        };

        let seq_nr = self.seq_nr;
        if pkt_type == PacketType::Data
            || pkt_type == PacketType::Syn
            || pkt_type == PacketType::Fin
        {
            self.seq_nr = self.seq_nr.wrapping_add(1);
        }

        let mut pkt = Packet::new(pkt_type, conn_id, seq_nr, self.ack_nr)
            .with_timestamps(timestamp_us(), self.reply_micro)
            .with_window(self.available_recv_window());

        // Add selective ACK if we have out-of-order packets
        if self.config.enable_sack && !self.ooo_packets.is_empty() && pkt_type == PacketType::State
        {
            let mut sack = SelectiveAck::default();
            for &seq in self.ooo_packets.keys() {
                let offset = seq.wrapping_sub(self.ack_nr).wrapping_sub(2);
                if usize::from(offset) < MAX_OOO_PACKETS {
                    sack.set_acked(offset);
                }
            }
            pkt = pkt.with_selective_ack(sack);
        }

        pkt.payload = payload;
        pkt
    }

    /// Send a packet and track it for retransmission
    async fn send_packet(&mut self, pkt: Packet) -> io::Result<()> {
        let data = pkt.encode();
        let payload = pkt.payload.clone();
        let seq_nr = pkt.seq_nr;
        let packet_type = pkt.packet_type;
        let track = pkt.is_data() || pkt.is_syn() || pkt.is_fin();

        // Track for retransmission if it consumes a sequence number. Done
        // before sending: if the caller is cancelled while the channel is
        // full, the number is used up and the packet has to follow later.
        if track {
            let mut pending = PendingPacket::new(seq_nr, data, payload);
            pending.packet_type = packet_type;
            self.congestion.on_send(pending.size);
            self.pending_packets.insert(seq_nr, pending);
        }

        self.send_packet_direct(pkt).await
    }

    /// Send a packet without tracking
    async fn send_packet_direct(&mut self, pkt: Packet) -> io::Result<()> {
        let data = pkt.encode();

        self.packet_tx
            .send((data, self.remote_addr))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::ConnectionReset, "Send channel closed"))?;

        self.stats.packets_sent += 1;
        if !pkt.payload.is_empty() {
            self.stats.bytes_sent += pkt.payload.len() as u64;
        }
        self.last_send_time = Instant::now();
        self.last_window_sent = pkt.wnd_size;
        if pkt.is_state() || pkt.is_data() || pkt.is_fin() {
            self.last_ack_sent = pkt.ack_nr;
        }

        Ok(())
    }

    /// Check for timeouts and perform retransmissions
    pub async fn check_retransmits(&mut self) -> io::Result<()> {
        let rto = self.congestion.rto();
        let timed_out: Vec<u16> = self
            .pending_packets
            .values()
            .filter(|pkt| !pkt.lost && pkt.last_sent.elapsed() > rto)
            .map(|pkt| pkt.seq_nr)
            .collect();

        if timed_out.is_empty() {
            let found = self.detect_losses();
            return self.resend_lost(found).await;
        }

        if self.timeouts_in_a_row >= MAX_TIMEOUTS {
            self.state = ConnectionState::TimedOut;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Max retransmits exceeded",
            ));
        }
        self.timeouts_in_a_row += 1;
        self.stats.timeouts += 1;

        // One backoff per timer pass, not per packet. The window is down to
        // one packet; acknowledgments open it for the others.
        self.mark_lost(timed_out);
        self.congestion.on_timeout();
        self.recovery_end = self.seq_nr.wrapping_sub(1);
        self.resend_lost(true).await
    }

    /// Send an ACK if new data has arrived since the last one, or if the
    /// reader has made room in a mostly full receive window. A peer blocked
    /// on that window sends nothing we could answer with the new size.
    pub async fn maybe_send_ack(&mut self) -> io::Result<()> {
        let half = self.recv_window / 2;
        let freed = self
            .available_recv_window()
            .saturating_sub(self.last_window_sent);
        let window_reopened = self.last_window_sent < half && freed >= half.min(2 * MSS);

        if (self.ack_nr != self.last_ack_sent || window_reopened) && self.state.can_receive_data() {
            let pkt = self.build_packet(PacketType::State, Vec::new());
            self.send_packet_direct(pkt).await?;
        }
        Ok(())
    }

    /// Calculate available receive window
    fn available_recv_window(&self) -> u32 {
        let used = self.buffered_bytes().min(u32::MAX as usize) as u32;
        self.recv_window.saturating_sub(used)
    }

    /// Get connection state
    pub fn state(&self) -> ConnectionState {
        self.state
    }

    /// Get statistics
    pub fn stats(&self) -> &ConnectionStats {
        &self.stats
    }

    /// Check if there's data available to read
    pub fn has_data(&self) -> bool {
        !self.recv_buffer.is_empty()
    }

    /// Get amount of data available to read
    pub fn available_data(&self) -> usize {
        self.recv_buffer.len()
    }
}

/// Check if seq_a comes before or equals seq_b (handles wrapping)
fn seq_before_eq(seq_a: u16, seq_b: u16) -> bool {
    let diff = seq_b.wrapping_sub(seq_a);
    diff == 0 || diff < 32768
}

/// Check if seq_a comes after seq_b (handles wrapping)
fn seq_after(seq_a: u16, seq_b: u16) -> bool {
    let diff = seq_a.wrapping_sub(seq_b);
    diff > 0 && diff < 32768
}

/// Callback the socket driver runs when the connection ends, used by the
/// multiplexer to deregister the connection.
pub type CleanupFn = Box<dyn FnOnce() + Send>;

/// Owns the cleanup callback for the lifetime of the driver future.
///
/// A plain "call cleanup at the end" of the driver would leak the
/// multiplexer's `(addr, conn_id)` entry whenever the future is dropped early.
/// Running the callback from `Drop` covers normal exit, panic, and runtime
/// shutdown alike.
struct CleanupGuard(Option<CleanupFn>);

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

/// High-level uTP socket
pub struct UtpSocket {
    inner: Arc<Mutex<UtpSocketInner>>,
    /// Signalled by the driver whenever state, buffers, or windows change
    wakeup: Arc<Notify>,
    /// Never sent on: dropping it with the socket tells the driver to close
    /// the connection and end
    _dropped: oneshot::Sender<()>,
    remote_addr: SocketAddr,
}

impl UtpSocket {
    /// Create a new outgoing socket. `conn_id` is our receive ID (the ID
    /// the multiplexer must route to us).
    pub fn new_outgoing(
        remote_addr: SocketAddr,
        conn_id: u16,
        packet_tx: PacketSender,
        packet_rx: PacketReceiver,
        config: UtpConfig,
        cleanup: Option<CleanupFn>,
    ) -> Self {
        let inner = Arc::new(Mutex::new(UtpSocketInner::new_outgoing(
            remote_addr,
            conn_id,
            packet_tx,
            config,
        )));
        Self::with_driver(inner, packet_rx, remote_addr, cleanup)
    }

    /// Create a new incoming socket from a received SYN.
    pub fn new_incoming(
        remote_addr: SocketAddr,
        syn_conn_id: u16,
        peer_seq_nr: u16,
        packet_tx: PacketSender,
        packet_rx: PacketReceiver,
        config: UtpConfig,
        cleanup: Option<CleanupFn>,
    ) -> Self {
        let inner = Arc::new(Mutex::new(UtpSocketInner::new_incoming(
            remote_addr,
            syn_conn_id,
            peer_seq_nr,
            packet_tx,
            config,
        )));
        Self::with_driver(inner, packet_rx, remote_addr, cleanup)
    }

    fn with_driver(
        inner: Arc<Mutex<UtpSocketInner>>,
        mut packet_rx: PacketReceiver,
        remote_addr: SocketAddr,
        cleanup: Option<CleanupFn>,
    ) -> Self {
        let wakeup = Arc::new(Notify::new());
        let (dropped_tx, mut dropped_rx) = oneshot::channel::<()>();

        let driver_inner = Arc::clone(&inner);
        let driver_wakeup = Arc::clone(&wakeup);
        // Built outside the async block so it is part of the future's
        // captured state: it runs even if the task is dropped before its
        // first poll.
        let cleanup = CleanupGuard(cleanup);
        tokio::spawn(async move {
            let _cleanup = cleanup;
            let mut tick = tokio::time::interval(DRIVER_TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            // Set once the socket has been dropped
            let mut linger_deadline = None;

            loop {
                let mut done = tokio::select! {
                    pkt = packet_rx.recv() => {
                        let mut guard = driver_inner.lock().await;
                        match pkt {
                            Some(pkt) => {
                                let _ = guard.process_packet(pkt).await;
                                let _ = guard.maybe_send_ack().await;
                            }
                            None => {
                                // Multiplexer gone
                                if !guard.state.is_closed() {
                                    guard.state = ConnectionState::Reset;
                                }
                            }
                        }
                        guard.state.is_closed()
                    }
                    _ = tick.tick() => {
                        let mut guard = driver_inner.lock().await;
                        if guard.check_retransmits().await.is_err() && !guard.state.is_closed() {
                            // Cannot send any more. Readers and writers go by
                            // the state, and nobody wakes them after this.
                            guard.state = ConnectionState::Reset;
                        }
                        let _ = guard.maybe_send_ack().await;
                        guard.state.is_closed()
                    }
                    _ = &mut dropped_rx, if linger_deadline.is_none() => {
                        // Like a closed TCP socket: tell the peer, and stay
                        // until it has everything that was written.
                        linger_deadline = Some(tokio::time::Instant::now() + LINGER_TIMEOUT);
                        let mut guard = driver_inner.lock().await;
                        let _ = guard.close().await;
                        !guard.fin_sent
                    }
                };

                if let Some(deadline) = linger_deadline {
                    done |= tokio::time::Instant::now() >= deadline
                        || driver_inner.lock().await.pending_packets.is_empty();
                }

                // Also wakes writers on every tick: the congestion window
                // refills as ACKs are processed above.
                driver_wakeup.notify_waiters();
                if done {
                    break;
                }
            }
            // `_cleanup` drops here and deregisters the connection.
        });

        Self {
            inner,
            wakeup,
            _dropped: dropped_tx,
            remote_addr,
        }
    }

    /// Connect to remote peer (send SYN, wait for the handshake)
    pub async fn connect(&self) -> io::Result<()> {
        {
            let mut inner = self.inner.lock().await;
            inner.connect().await?;
        }

        let result = timeout(Duration::from_secs(15), async {
            loop {
                // Registered before checking the state: the driver ends right
                // after announcing a failure, without waking us again.
                let notified = self.wakeup.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                {
                    let inner = self.inner.lock().await;
                    if inner.state == ConnectionState::Connected {
                        return Ok(());
                    }
                    if inner.state.is_closed() {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionRefused,
                            format!("Connection failed: {}", inner.state),
                        ));
                    }
                }
                notified.await;
            }
        })
        .await;

        match result {
            Ok(r) => r,
            Err(_) => {
                let mut inner = self.inner.lock().await;
                inner.state = ConnectionState::TimedOut;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Connection timeout",
                ))
            }
        }
    }

    /// Accept an incoming connection (send SYN-ACK)
    pub async fn accept(&self) -> io::Result<()> {
        let mut inner = self.inner.lock().await;
        inner.accept().await
    }

    /// Read data from the socket
    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            // Register for wakeups BEFORE checking state so a packet that
            // arrives in between is not missed.
            let notified = self.wakeup.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut inner = self.inner.lock().await;
                if inner.has_data() {
                    return Ok(inner.read_data(buf));
                }
                if inner.fin_received {
                    return Ok(0); // EOF
                }
                if inner.state.is_closed() {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("Connection closed: {}", inner.state),
                    ));
                }
            }

            notified.await;
        }
    }

    /// Read exactly len bytes
    pub async fn read_exact(&self, buf: &mut [u8]) -> io::Result<()> {
        let mut total = 0;
        while total < buf.len() {
            let n = self.read(&mut buf[total..]).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Unexpected EOF",
                ));
            }
            total += n;
        }
        Ok(())
    }

    /// Write all data to the socket, waiting on the congestion window as
    /// needed. The driver task keeps processing ACKs meanwhile, so this
    /// cannot livelock against an idle reader.
    pub async fn write_all(&self, data: &[u8]) -> io::Result<()> {
        let mut offset = 0;
        let mut last_progress = tokio::time::Instant::now();
        while offset < data.len() {
            let notified = self.wakeup.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let sent = {
                let mut inner = self.inner.lock().await;
                if inner.state.is_closed() {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("Connection closed: {}", inner.state),
                    ));
                }
                inner.send_data(&data[offset..]).await?
            };
            offset += sent;

            if sent > 0 {
                last_progress = tokio::time::Instant::now();
            } else {
                // Window full: wait for the driver to free it up. It wakes us
                // on every tick, so the deadline must not restart each time.
                let deadline = last_progress + WRITE_STALL_TIMEOUT;
                if timeout_at(deadline, notified).await.is_err() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "uTP write stalled (window never opened)",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Flush (no-op: packets are sent as they are queued)
    pub async fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    /// Shutdown the socket (send FIN)
    pub async fn shutdown(&self) -> io::Result<()> {
        let mut inner = self.inner.lock().await;
        inner.close().await
    }

    /// Get peer address
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.remote_addr)
    }

    /// Get connection state
    pub async fn state(&self) -> ConnectionState {
        self.inner.lock().await.state
    }

    /// Get inner for direct access (used in tests)
    pub fn inner(&self) -> Arc<Mutex<UtpSocketInner>> {
        self.inner.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_seq_comparison() {
        // Normal case
        assert!(seq_before_eq(10, 20));
        assert!(seq_before_eq(10, 10));
        assert!(!seq_before_eq(20, 10));

        // Wrap around
        assert!(seq_before_eq(65530, 5));
        assert!(!seq_before_eq(5, 65530));

        assert!(seq_after(20, 10));
        assert!(!seq_after(10, 10));
        assert!(seq_after(5, 65530));
    }

    #[test]
    fn test_connection_id_orientation() {
        let (tx, _rx) = mpsc::channel(4);
        let outgoing = UtpSocketInner::new_outgoing(
            "127.0.0.1:1".parse().unwrap(),
            100,
            tx.clone(),
            UtpConfig::default(),
        );
        // BEP 29: initiator receives on C, sends with C + 1
        assert_eq!(outgoing.recv_conn_id, 100);
        assert_eq!(outgoing.send_conn_id, 101);

        let incoming = UtpSocketInner::new_incoming(
            "127.0.0.1:1".parse().unwrap(),
            100, // the SYN's connection id
            1,
            tx,
            UtpConfig::default(),
        );
        // Acceptor: sends with C, receives on C + 1
        assert_eq!(incoming.send_conn_id, 100);
        assert_eq!(incoming.recv_conn_id, 101);
    }

    #[tokio::test]
    async fn test_duplicate_data_replaces_lost_ack_and_reports_gaps() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut sock = UtpSocketInner::new_incoming(
            "127.0.0.1:1".parse().unwrap(),
            100,
            1,
            tx,
            UtpConfig::default(),
        );
        sock.state = ConnectionState::Connected;
        let data = Packet::data(101, 2, 0, b"hello".to_vec());
        sock.process_packet(data.clone()).await.unwrap();
        sock.maybe_send_ack().await.unwrap();
        let first_ack = Packet::decode(&rx.try_recv().unwrap().0).unwrap();
        assert_eq!(first_ack.ack_nr, 2);

        // Discard that ACK as if it were lost, then retransmit the same data.
        sock.process_packet(data).await.unwrap();
        sock.maybe_send_ack().await.unwrap();
        let replacement = rx.try_recv().expect("lost ACK must be sent again");
        let replacement = Packet::decode(&replacement.0).unwrap();
        assert!(replacement.is_state());
        assert_eq!(replacement.ack_nr, 2);
        assert_eq!(sock.available_data(), 5, "duplicate data was delivered");

        // Out-of-order data also needs feedback even without a new cumulative ACK.
        sock.process_packet(Packet::data(101, 4, 0, b"later".to_vec()))
            .await
            .unwrap();
        sock.maybe_send_ack().await.unwrap();
        let gap_ack = rx
            .try_recv()
            .expect("out-of-order data must be acknowledged");
        let gap_ack = Packet::decode(&gap_ack.0).unwrap();
        assert_eq!(gap_ack.ack_nr, 2);
        assert!(gap_ack.selective_ack.unwrap().is_acked(0));
        assert_eq!(sock.available_data(), 5, "gap was exposed to the reader");
    }

    #[tokio::test]
    async fn test_receive_window_bounds_buffered_data() {
        let (tx, _rx) = mpsc::channel(64);
        let config = UtpConfig {
            recv_window: 10,
            ..UtpConfig::default()
        };
        let mut sock =
            UtpSocketInner::new_incoming("127.0.0.1:1".parse().unwrap(), 100, 1, tx, config);
        sock.state = ConnectionState::Connected;

        // 5 bytes fit (window 10)
        sock.process_packet(Packet::data(101, 2, 0, b"12345".to_vec()))
            .await
            .unwrap();
        assert_eq!(sock.ack_nr, 2);
        assert_eq!(sock.available_data(), 5);

        // The next in-order packet would overrun the window: it must be
        // dropped and NOT acknowledged, so the peer retransmits later.
        sock.process_packet(Packet::data(101, 3, 0, b"678901".to_vec()))
            .await
            .unwrap();
        assert_eq!(sock.ack_nr, 2, "window overrun must not be acked");
        assert_eq!(
            sock.available_data(),
            5,
            "window overrun must not be buffered"
        );

        // Out-of-order packets are bounded by the same window
        sock.process_packet(Packet::data(101, 5, 0, b"abcde".to_vec()))
            .await
            .unwrap();
        assert_eq!(sock.ooo_packets.len(), 1, "5 ooo bytes fit (5 + 5 <= 10)");
        sock.process_packet(Packet::data(101, 6, 0, b"f".to_vec()))
            .await
            .unwrap();
        assert_eq!(
            sock.ooo_packets.len(),
            1,
            "ooo packet beyond the window must be dropped"
        );

        // Once the reader drains the buffer the retransmission is accepted
        let mut buf = [0u8; 16];
        assert_eq!(sock.read_data(&mut buf), 5);
        sock.process_packet(Packet::data(101, 3, 0, b"6789".to_vec()))
            .await
            .unwrap();
        assert_eq!(sock.ack_nr, 3);
        assert_eq!(sock.available_data(), 4);
    }

    #[tokio::test]
    async fn test_syn_carries_recv_id_and_data_carries_send_id() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut sock = UtpSocketInner::new_outgoing(
            "127.0.0.1:1".parse().unwrap(),
            500,
            tx,
            UtpConfig::default(),
        );

        sock.connect().await.unwrap();
        let (syn_bytes, _) = rx.recv().await.unwrap();
        let syn = Packet::decode(&syn_bytes).unwrap();
        assert!(syn.is_syn());
        assert_eq!(syn.connection_id, 500, "SYN must carry the receive ID");

        // Fake the SYN-ACK: peer's seq starts at 700, acks our SYN (seq 1)
        sock.process_packet(Packet::state(501, 700, 1).with_window(64 * 1024))
            .await
            .unwrap();
        assert_eq!(sock.state, ConnectionState::Connected);
        assert_eq!(
            sock.ack_nr, 699,
            "ack_nr must be syn-ack seq minus one, or the first data packet is dropped"
        );

        sock.send_data(b"hello").await.unwrap();
        let (data_bytes, _) = rx.recv().await.unwrap();
        let data = Packet::decode(&data_bytes).unwrap();
        assert!(data.is_data());
        assert_eq!(data.connection_id, 501, "data must carry the send ID");

        // Peer's first data packet (seq 700) must be accepted in order
        sock.process_packet(Packet::data(501, 700, 2, b"world".to_vec()))
            .await
            .unwrap();
        assert_eq!(
            sock.available_data(),
            5,
            "first peer data packet was dropped"
        );
    }

    const PEER: &str = "127.0.0.1:1";

    type Sent = mpsc::Receiver<(Vec<u8>, SocketAddr)>;

    /// An accepted connection: receives on 101, peer's next seq is 2.
    fn connected_inner(config: UtpConfig) -> (UtpSocketInner, Sent) {
        let (tx, rx) = mpsc::channel(256);
        let mut sock = UtpSocketInner::new_incoming(PEER.parse().unwrap(), 100, 1, tx, config);
        sock.state = ConnectionState::Connected;
        (sock, rx)
    }

    /// Everything the socket has sent so far.
    fn sent_packets(rx: &mut Sent) -> Vec<Packet> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|(bytes, _)| Packet::decode(&bytes).unwrap())
            .collect()
    }

    /// A connected socket with its driver running, its outgoing packets, and
    /// the channel that feeds it incoming ones. Our next seq is 2, the
    /// peer's is 700.
    async fn connected_socket() -> (UtpSocket, Sent, mpsc::Sender<Packet>) {
        let (out_tx, mut out_rx) = mpsc::channel(1024);
        let (in_tx, in_rx) = mpsc::channel(256);
        let sock = UtpSocket::new_outgoing(
            PEER.parse().unwrap(),
            500,
            out_tx,
            in_rx,
            UtpConfig::default(),
            None,
        );
        let (connected, ()) = tokio::join!(sock.connect(), async {
            out_rx.recv().await.unwrap();
            let syn_ack = Packet::state(500, 700, 1).with_window(64 * 1024);
            in_tx.send(syn_ack).await.unwrap();
        });
        connected.unwrap();
        (sock, out_rx, in_tx)
    }

    /// The acceptor may send data right after its SYN-ACK. If that SYN-ACK is
    /// lost, the one answering the retransmitted SYN must still name the
    /// first data packet, or the initiator skips what was already sent.
    #[tokio::test]
    async fn test_repeated_syn_ack_does_not_skip_sent_data() {
        let (tx, mut rx) = mpsc::channel(16);
        let config = UtpConfig::default();
        let mut acceptor =
            UtpSocketInner::new_incoming(PEER.parse().unwrap(), 500, 1, tx, config.clone());
        acceptor.accept().await.unwrap();
        acceptor.send_data(b"hello").await.unwrap();
        let first = sent_packets(&mut rx); // SYN-ACK (lost), data (too early)

        acceptor.process_packet(Packet::syn(500, 1)).await.unwrap();
        let syn_ack = sent_packets(&mut rx).remove(0);

        let (tx, _rx) = mpsc::channel(16);
        let mut initiator = UtpSocketInner::new_outgoing(PEER.parse().unwrap(), 500, tx, config);
        initiator.connect().await.unwrap();
        initiator.process_packet(syn_ack).await.unwrap();
        // The acceptor retransmits its data.
        initiator.process_packet(first[1].clone()).await.unwrap();
        assert_eq!(initiator.available_data(), 5, "first data packet was lost");
    }

    #[tokio::test]
    async fn test_fin_payload_dropped_by_full_window_is_not_acked() {
        let (mut sock, _rx) = connected_inner(UtpConfig {
            recv_window: 5,
            ..UtpConfig::default()
        });
        sock.process_packet(Packet::data(101, 2, 0, b"12345".to_vec()))
            .await
            .unwrap();
        let mut fin = Packet::fin(101, 3, 0);
        fin.payload = b"tail".to_vec();
        sock.process_packet(fin.clone()).await.unwrap();
        assert_eq!(sock.ack_nr, 2, "acknowledged a payload it threw away");
        assert!(!sock.fin_received);

        // The retransmission succeeds once the reader has caught up.
        assert_eq!(sock.read_data(&mut [0; 16]), 5);
        sock.process_packet(fin).await.unwrap();
        assert_eq!(sock.available_data(), 4);
        assert!(sock.fin_received);
    }

    /// Both sides close at once: the peer's FIN does not acknowledge our
    /// data, which must keep being retransmitted.
    #[tokio::test]
    async fn test_peer_fin_does_not_abandon_unacked_data() {
        let (mut sock, _rx) = connected_inner(UtpConfig::default());
        let last_acked = sock.seq_nr.wrapping_sub(1);
        sock.send_data(b"hello").await.unwrap();
        sock.close().await.unwrap();

        sock.process_packet(Packet::fin(101, 2, last_acked))
            .await
            .unwrap();
        assert_eq!(sock.pending_packets.len(), 2);
        assert!(!sock.state.is_closed(), "gave up on unacknowledged data");

        let all_acked = sock.seq_nr.wrapping_sub(1);
        sock.process_packet(Packet::state(101, 3, all_acked))
            .await
            .unwrap();
        assert_eq!(sock.state, ConnectionState::Closed);
    }

    #[tokio::test]
    async fn test_retransmitted_fin_is_acked_again() {
        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        sock.process_packet(Packet::fin(101, 2, 0)).await.unwrap();
        assert_eq!(sent_packets(&mut rx).len(), 1); // lost on the way

        sock.process_packet(Packet::fin(101, 2, 0)).await.unwrap();
        let again = sent_packets(&mut rx);
        assert_eq!(
            again.len(),
            1,
            "the peer retries its FIN until it times out"
        );
        assert_eq!(again[0].ack_nr, 2);
    }

    /// Nothing sent after the FIN reaches the peer's reader, so accepting it
    /// would report success for lost data.
    #[tokio::test]
    async fn test_write_after_shutdown_is_rejected() {
        let (mut sock, _rx) = connected_inner(UtpConfig::default());
        sock.close().await.unwrap();
        assert!(sock.send_data(b"late").await.is_err());
    }

    /// `PeerConnection::disconnect` shuts down and drops: data and FIN still
    /// in flight must be retransmitted, as they are for a closed TCP socket.
    #[tokio::test]
    async fn test_dropped_socket_still_retransmits() {
        let (sock, mut rx, in_tx) = connected_socket().await;
        sock.write_all(b"hello").await.unwrap();
        sock.shutdown().await.unwrap();
        assert_eq!(sent_packets(&mut rx).len(), 2);
        drop(sock); // both packets are lost

        let mut resent = Vec::new();
        while resent.len() < 2 {
            let next = timeout(Duration::from_millis(1500), rx.recv()).await;
            let (bytes, _) = next.unwrap().expect("socket died with unacked data");
            resent.push(Packet::decode(&bytes).unwrap());
        }
        assert_eq!(resent[0].payload, b"hello");
        assert!(resent[1].is_fin());

        // Fully acknowledged: the driver ends.
        in_tx.send(Packet::state(500, 700, 3)).await.unwrap();
        timeout(Duration::from_secs(1), in_tx.closed())
            .await
            .expect("driver outlived the connection");
    }

    /// A socket dropped without `shutdown()` tells the peer, which otherwise
    /// waits forever if it only reads.
    #[tokio::test]
    async fn test_dropped_socket_sends_fin() {
        let (sock, mut rx, _in_tx) = connected_socket().await;
        drop(sock);
        let next = timeout(Duration::from_secs(1), rx.recv()).await;
        let (bytes, _) = next.unwrap().expect("socket vanished silently");
        assert!(Packet::decode(&bytes).unwrap().is_fin());
    }

    /// The driver also ends when it cannot send any more. Readers blocked at
    /// that point have nobody left to wake them.
    #[tokio::test]
    async fn test_failed_retransmit_wakes_reader() {
        let (sock, rx, _in_tx) = connected_socket().await;
        sock.write_all(b"hello").await.unwrap();
        for pending in sock.inner().lock().await.pending_packets.values_mut() {
            pending.last_sent -= Duration::from_secs(10);
        }
        drop(rx);
        let read = timeout(Duration::from_secs(1), sock.read(&mut [0; 8])).await;
        assert!(read.expect("reader hangs on a dead connection").is_err());
    }

    /// The driver wakes writers on every tick, so the stall timeout has to
    /// measure lack of progress, not lack of wakeups.
    #[tokio::test(start_paused = true)]
    async fn test_stalled_write_times_out() {
        let (sock, _rx, _in_tx) = connected_socket().await;
        let write = timeout(WRITE_STALL_TIMEOUT * 2, sock.write_all(&[0; 64 * 1024])).await;
        let error = write.expect("stall timeout never fired").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// Cancelling a write or shutdown that waits for room in the send channel
    /// must not lose the sequence number it already took.
    #[tokio::test]
    async fn test_cancelled_send_leaves_no_sequence_gap() {
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send((Vec::new(), PEER.parse().unwrap())).unwrap();
        let mut sock =
            UtpSocketInner::new_incoming(PEER.parse().unwrap(), 100, 1, tx, UtpConfig::default());
        sock.state = ConnectionState::Connected;

        let brief = Duration::from_millis(10);
        assert!(timeout(brief, sock.send_data(b"hello")).await.is_err());
        assert_eq!(sock.pending_packets.len(), 1, "seq used up but not tracked");

        assert!(timeout(brief, sock.close()).await.is_err());
        assert!(timeout(brief, sock.close()).await.is_ok(), "second FIN");
        assert_eq!(sock.pending_packets.len(), 2);
        assert_eq!(sock.state, ConnectionState::FinSent);
    }

    /// Once the peer has seen a closed window it stops sending, so nothing it
    /// does will make us report that the reader has caught up.
    #[tokio::test]
    async fn test_drained_reader_reopens_window() {
        let (mut sock, mut rx) = connected_inner(UtpConfig {
            recv_window: 10_000,
            ..UtpConfig::default()
        });
        sock.process_packet(Packet::data(101, 2, 0, vec![0; 10_000]))
            .await
            .unwrap();
        assert_eq!(sent_packets(&mut rx).pop().unwrap().wnd_size, 0);

        sock.read_data(&mut [0; 10_000]);
        sock.maybe_send_ack().await.unwrap();
        let update = sent_packets(&mut rx).pop().expect("no window update");
        assert!(update.is_state());
        assert_eq!(update.wnd_size, 10_000);

        // Once is enough.
        sock.maybe_send_ack().await.unwrap();
        assert!(sent_packets(&mut rx).is_empty());
    }

    /// Probes of a closed window are dropped by the receiver and back the RTO
    /// off to a minute; that is not congestion once the window reopens.
    #[tokio::test]
    async fn test_reopened_window_ends_rto_backoff() {
        let (mut sock, _rx) = connected_inner(UtpConfig::default());
        let last_acked = sock.seq_nr.wrapping_sub(1);
        sock.process_packet(Packet::state(101, 2, last_acked))
            .await
            .unwrap();
        let rto = sock.congestion.rto();
        sock.send_data(b"probe").await.unwrap();
        for _ in 0..6 {
            sock.congestion.on_timeout();
        }
        let reopened = Packet::state(101, 2, last_acked).with_window(64 * 1024);
        sock.process_packet(reopened).await.unwrap();
        assert_eq!(sock.congestion.rto(), rto);
    }

    /// BEP 29: a packet may only be sent if it fits the peer's window. One
    /// that does not is dropped on arrival and costs a full RTO.
    #[tokio::test]
    async fn test_send_respects_remote_window() {
        let (mut sock, _rx) = connected_inner(UtpConfig::default());
        sock.remote_window = 2_000;
        let sent = sock.send_data(&[0; 5_000]).await.unwrap();
        assert_eq!(sent, MAX_PAYLOAD_SIZE, "second packet overruns the window");
    }

    /// A STATE packet acknowledging everything up to `ack_nr` and, selectively,
    /// the packets in `sacked`.
    fn selective_ack(ack_nr: u16, sacked: std::ops::RangeInclusive<u16>) -> Packet {
        let mut pkt = Packet::state(101, 2, ack_nr);
        pkt.wnd_size = 1 << 20;
        let mut sack = SelectiveAck::default();
        for seq in sacked {
            sack.set_acked(seq - ack_nr - 2);
        }
        pkt.selective_ack = Some(sack);
        pkt
    }

    /// Make `seq_nr` the first one used, instead of a random one.
    fn start_at(sock: &mut UtpSocketInner, seq_nr: u16) {
        sock.seq_nr = seq_nr;
        sock.recovery_end = seq_nr.wrapping_sub(1);
    }

    /// Let a second pass for everything in flight.
    fn age_packets(sock: &mut UtpSocketInner) {
        for pending in sock.pending_packets.values_mut() {
            pending.last_sent -= Duration::from_secs(1);
        }
    }

    /// Sequence numbers of the data packets sent since the last call.
    fn sent_data(rx: &mut Sent) -> Vec<u16> {
        sent_packets(rx)
            .iter()
            .filter(|pkt| pkt.is_data())
            .map(|pkt| pkt.seq_nr)
            .collect()
    }

    /// BEP 29: a packet is lost once three later ones have been acknowledged.
    /// It must be sent again right away, not after the retransmission timeout,
    /// and the window is halved rather than collapsed.
    #[tokio::test]
    async fn test_lost_packet_is_resent_without_timeout() {
        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        let first = 1_000;
        start_at(&mut sock, first);
        for _ in 0..8 {
            sock.send_data(b"x").await.unwrap();
        }
        sent_data(&mut rx);
        sock.congestion.set_cwnd(100_000);
        age_packets(&mut sock);

        // `first` is missing; two packets behind it could be reordering.
        sock.process_packet(selective_ack(first - 1, first + 1..=first + 2))
            .await
            .unwrap();
        assert!(sent_data(&mut rx).is_empty());

        sock.process_packet(selective_ack(first - 1, first + 1..=first + 3))
            .await
            .unwrap();
        assert_eq!(sent_data(&mut rx), [first]);
        let halved = sock.congestion.cwnd();
        assert!((50_000..60_000).contains(&halved), "window is {halved}");

        // More of the same news changes nothing...
        sock.process_packet(selective_ack(first - 1, first + 1..=first + 7))
            .await
            .unwrap();
        assert!(sent_data(&mut rx).is_empty());

        // ...but three packets sent after the resend show that it got lost
        // as well. That is a new loss event.
        for _ in 0..3 {
            sock.send_data(b"y").await.unwrap();
        }
        assert_eq!(sent_data(&mut rx).len(), 3);
        age_packets(&mut sock);
        sock.process_packet(selective_ack(first - 1, first + 1..=first + 10))
            .await
            .unwrap();
        assert_eq!(sent_data(&mut rx), [first]);
    }

    /// A packet overtaken by later ones is not lost. Taking it for lost would
    /// halve the window every round trip on a path with jitter.
    #[tokio::test]
    async fn test_reordering_is_not_loss() {
        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        start_at(&mut sock, 1_000);
        for _ in 0..30 {
            sock.congestion.on_ack(0, 0, Some(200_000)); // steady RTT of 200 ms
        }
        for _ in 0..8 {
            sock.send_data(b"x").await.unwrap();
        }
        sent_data(&mut rx);
        sock.congestion.set_cwnd(100_000);
        for pending in sock.pending_packets.values_mut() {
            pending.first_sent -= Duration::from_millis(200);
            pending.last_sent = pending.first_sent;
        }

        sock.process_packet(selective_ack(999, 1_001..=1_006))
            .await
            .unwrap();
        sock.check_retransmits().await.unwrap();
        assert!(sent_data(&mut rx).is_empty());
        assert!(sock.congestion.cwnd() >= 100_000);

        // With no further acknowledgment, the timer notices that the packet
        // is overdue (well before the retransmission timeout).
        for pending in sock.pending_packets.values_mut() {
            pending.last_sent -= sock.congestion.reordering_timeout();
        }
        sock.check_retransmits().await.unwrap();
        assert_eq!(sent_data(&mut rx), [1_000]);
    }

    /// A timeout used to send everything outstanding at once, which overflowed
    /// the buffer that had dropped it, until the connection was given up.
    #[tokio::test]
    async fn test_timeout_resends_within_the_window() {
        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        start_at(&mut sock, 1_000);
        sock.congestion.set_cwnd(100_000);
        let sent = sock.send_data(&[7; 40 * MAX_PAYLOAD_SIZE]).await.unwrap();
        assert_eq!(sent, 40 * MAX_PAYLOAD_SIZE);
        sent_data(&mut rx);

        for pending in sock.pending_packets.values_mut() {
            pending.last_sent -= Duration::from_secs(10);
        }
        sock.check_retransmits().await.unwrap();
        assert_eq!(sent_data(&mut rx), [1_000]);
        assert_eq!(sock.send_data(b"new").await.unwrap(), 0, "lost data first");

        // Acknowledgments open the window for the rest, oldest first.
        let mut resent = vec![1_000];
        while resent.len() < 40 {
            let acked = *resent.last().unwrap();
            let mut ack = Packet::state(101, 2, acked);
            ack.wnd_size = 1 << 20;
            sock.process_packet(ack).await.unwrap();
            let burst = sent_data(&mut rx);
            assert!(!burst.is_empty(), "recovery stopped after {acked}");
            assert!(burst.len() < 30, "burst of {}", burst.len());
            resent.extend(burst);
        }
        assert_eq!(resent, (1_000..1_040).collect::<Vec<u16>>());
        assert_eq!(sock.send_data(b"new").await.unwrap(), 3);
    }

    /// Packets held up behind a lost one are acknowledged together with it.
    /// They waited for the resend; that is not the path's round trip time.
    #[tokio::test]
    async fn test_waiting_for_a_resend_is_not_round_trip_time() {
        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        start_at(&mut sock, 1_000);
        for _ in 0..30 {
            sock.congestion.on_ack(0, 0, Some(40_000));
        }
        let rto = sock.congestion.rto();
        for _ in 0..5 {
            sock.send_data(b"x").await.unwrap();
        }
        for pending in sock.pending_packets.values_mut() {
            pending.first_sent -= Duration::from_secs(5);
        }
        sock.pending_packets.get_mut(&1_000).unwrap().retransmits = 1;

        sock.process_packet(Packet::state(101, 2, 1_004))
            .await
            .unwrap();
        assert!(sock.pending_packets.is_empty());
        assert_eq!(sock.congestion.rto(), rto);
        sent_data(&mut rx);
    }

    /// One missing packet must not cost the rest of a full window: whatever
    /// the advertised window admits is kept, and reported to the peer.
    #[tokio::test]
    async fn test_full_window_behind_a_gap_is_kept_and_reported() {
        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        let count = (sock.recv_window as usize / MAX_PAYLOAD_SIZE) as u16 - 1;
        assert!(count > 700);
        for i in 1..=count {
            let data = vec![i as u8; MAX_PAYLOAD_SIZE];
            sock.process_packet(Packet::data(101, 2 + i, 0, data))
                .await
                .unwrap();
            let ack = sent_packets(&mut rx).pop().unwrap();
            // The first bit stands for the packet after the missing one.
            assert!(
                ack.selective_ack.unwrap().is_acked(i - 1),
                "packet {i} of {count} was not reported"
            );
        }
        sock.process_packet(Packet::data(101, 2, 0, vec![0; MAX_PAYLOAD_SIZE]))
            .await
            .unwrap();
        assert_eq!(sock.ack_nr, 2 + count);
        assert_eq!(
            sock.available_data(),
            (usize::from(count) + 1) * MAX_PAYLOAD_SIZE
        );
    }

    /// Only timeouts without any progress in between mean that the peer is
    /// gone.
    #[tokio::test]
    async fn test_progress_keeps_a_lossy_connection_alive() {
        async fn time_out(sock: &mut UtpSocketInner) -> io::Result<()> {
            for pending in sock.pending_packets.values_mut() {
                pending.last_sent -= Duration::from_secs(100);
            }
            sock.check_retransmits().await
        }

        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        start_at(&mut sock, 1_000);
        for _ in 0..3 {
            sock.send_data(b"x").await.unwrap();
        }
        for _ in 0..MAX_TIMEOUTS {
            time_out(&mut sock).await.unwrap();
        }
        sock.process_packet(selective_ack(999, 1_001..=1_001))
            .await
            .unwrap();
        for _ in 0..MAX_TIMEOUTS {
            time_out(&mut sock).await.unwrap();
        }
        assert!(time_out(&mut sock).await.is_err());
        assert_eq!(sock.state, ConnectionState::TimedOut);
        sent_data(&mut rx);
    }

    /// Several packets lost from one window are one sign of congestion.
    #[tokio::test]
    async fn test_window_is_halved_once_per_round_trip() {
        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        let first = 1_000;
        start_at(&mut sock, first);
        for _ in 0..10 {
            sock.send_data(b"x").await.unwrap();
        }
        sent_data(&mut rx);
        sock.congestion.set_cwnd(100_000);
        age_packets(&mut sock);

        // `first` and `first + 4` are missing.
        sock.process_packet(selective_ack(first - 1, first + 1..=first + 3))
            .await
            .unwrap();
        sock.process_packet(selective_ack(first + 3, first + 5..=first + 7))
            .await
            .unwrap();
        assert_eq!(sent_data(&mut rx), [first, first + 4]);
        assert!(
            sock.congestion.cwnd() >= 50_000,
            "halved twice: {}",
            sock.congestion.cwnd()
        );

        // A packet sent after that window is a loss of its own.
        for _ in 0..4 {
            sock.send_data(b"y").await.unwrap();
        }
        age_packets(&mut sock);
        sock.process_packet(selective_ack(first + 9, first + 11..=first + 13))
            .await
            .unwrap();
        assert!(sent_data(&mut rx).ends_with(&[first + 10]));
        assert!(sock.congestion.cwnd() < 40_000);
    }

    /// Sequence numbers wrap; so must everything that compares them.
    #[tokio::test]
    async fn test_lost_packet_is_found_across_sequence_wrap() {
        let (mut sock, mut rx) = connected_inner(UtpConfig::default());
        start_at(&mut sock, u16::MAX - 1);
        for _ in 0..5 {
            sock.send_data(b"x").await.unwrap();
        }
        sent_data(&mut rx);
        age_packets(&mut sock);

        // 65534 is missing; 65535, 0, and 1 have arrived.
        let mut pkt = selective_ack(0, 2..=4);
        pkt.ack_nr = u16::MAX - 2;
        sock.process_packet(pkt).await.unwrap();
        assert_eq!(sent_data(&mut rx), [u16::MAX - 1]);
    }

    /// Out-of-order data takes up receive window: a peer told otherwise sends
    /// packets that can only be dropped.
    #[tokio::test]
    async fn test_advertised_window_counts_out_of_order_data() {
        let (mut sock, mut rx) = connected_inner(UtpConfig {
            recv_window: 10,
            ..UtpConfig::default()
        });
        sock.process_packet(Packet::data(101, 3, 0, b"abcde".to_vec()))
            .await
            .unwrap();
        assert_eq!(sent_packets(&mut rx).pop().unwrap().wnd_size, 5);
    }

    /// Out-of-order data is acknowledged selectively and cannot be given
    /// back, so it must never keep out the packet that makes it readable.
    #[tokio::test]
    async fn test_missing_packet_fits_beside_out_of_order_data() {
        let (mut sock, _rx) = connected_inner(UtpConfig {
            recv_window: 10,
            ..UtpConfig::default()
        });
        for seq in [3, 4] {
            sock.process_packet(Packet::data(101, seq, 0, b"abcde".to_vec()))
                .await
                .unwrap();
        }
        sock.process_packet(Packet::data(101, 2, 0, b"12345".to_vec()))
            .await
            .unwrap();
        assert_eq!(sock.available_data(), 15, "connection is deadlocked");
    }
}
