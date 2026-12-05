#![allow(dead_code)] // the NAT is not wired to virtio-net yet
//! A small SLIRP-style userspace NAT.
//!
//! Scope of this first cut:
//!   * ARP: answers for the gateway/DNS addresses
//!   * DHCP: DISCOVER/REQUEST -> OFFER/ACK, static 10.0.2.15 lease
//!   * DNS: forwards UDP/53 to the host resolver
//!   * ICMP echo: answers pings for the gateway
//!   * TCP: terminates the guest connection, dials the real destination and
//!     relays bytes (no retransmission or out-of-order handling yet)
//!
//! A guest sees the classic 10.0.2.0/24 layout:
//!   guest 10.0.2.15, gateway 10.0.2.2, DNS 10.0.2.3.

use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const ETH_HEADER: usize = 14;
const ETH_IPV4: u16 = 0x0800;
const ETH_ARP: u16 = 0x0806;
const ETH_IPV6: u16 = 0x86dd;

const IP_PROTO_ICMP: u8 = 1;
const IP_PROTO_TCP: u8 = 6;
const IP_PROTO_UDP: u8 = 17;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

/// Largest TCP payload sent to the guest: Ethernet MTU 1500 minus IP and TCP
/// headers, the MSS a guest advertises on a standard link.
const TCP_MSS: usize = 1460;

fn trace() -> bool {
    crate::env_flag!("SERIALS_TRACE_NET")
}

/// The queried name of a DNS request, for logging.
fn dns_name(query: &[u8]) -> String {
    let mut name = String::new();
    let mut at = 12;
    while let Some(&len) = query.get(at) {
        if len == 0 {
            break;
        }
        let end = at + 1 + len as usize;
        match query.get(at + 1..end) {
            Some(label) => {
                if !name.is_empty() {
                    name.push('.');
                }
                name.push_str(&String::from_utf8_lossy(label));
            }
            None => break,
        }
        at = end;
    }
    name
}
/// Unacknowledged bytes allowed in flight to the guest per connection. Kept
/// below the 64 KiB window a guest advertises when it has not negotiated
/// window scaling, since this NAT does not track the real window.
const TCP_IN_FLIGHT: u32 = 32 * 1024;
/// Resend unacknowledged data to the guest after this long without progress.
const TCP_RTO: Duration = Duration::from_millis(300);
/// Segments resent per timeout.
const TCP_RETRANSMIT_SEGMENTS: usize = 4;
/// A flow that sees no traffic for this long is dropped.
const TCP_IDLE: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub struct SlirpConfig {
    pub host_mac: [u8; 6],
    pub guest_mac: [u8; 6],
    pub guest_ip: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub dns: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    pub lease_secs: u32,
}

impl Default for SlirpConfig {
    fn default() -> Self {
        SlirpConfig {
            host_mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x01],
            guest_mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            guest_ip: Ipv4Addr::new(10, 0, 2, 15),
            gateway: Ipv4Addr::new(10, 0, 2, 2),
            dns: Ipv4Addr::new(10, 0, 2, 3),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: Ipv4Addr::new(10, 0, 2, 255),
            lease_secs: 3600,
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct FlowKey {
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TcpState {
    SynAckSent,
    Established,
    Closing,
}

struct TcpFlow {
    stream: TcpStream,
    state: TcpState,
    /// Next sequence number we will send.
    send_seq: u32,
    /// Next sequence number expected from the guest.
    recv_seq: u32,
    /// Highest sequence number the guest has acknowledged.
    acked: u32,
    /// Data from the guest waiting for a writable socket.
    pending_out: Vec<u8>,
    /// Bytes sent to the guest and not yet acknowledged, starting at `acked`.
    unacked: VecDeque<u8>,
    /// When the guest last acknowledged something new (or we sent into an
    /// empty window); drives retransmission.
    last_progress: Instant,
    last_activity: Instant,
    /// The remote end has closed and our FIN has been sent.
    remote_fin: bool,
    /// The guest has sent its FIN.
    guest_fin: bool,
    /// The receive window the guest last advertised (unscaled: the NAT
    /// offers no window scaling). Data in flight never exceeds it, or the
    /// guest drops the excess and the flow crawls on retransmissions.
    window: u32,
}

pub struct Slirp {
    cfg: SlirpConfig,
    rx: VecDeque<Vec<u8>>,
    flows: HashMap<FlowKey, TcpFlow>,
    ip_id: u16,
    next_seq: u32,
    dns_server: Option<SocketAddrV4>,
    /// Echo replies from real hosts, produced by the ping threads.
    icmp_replies: Receiver<(Ipv4Addr, Vec<u8>)>,
    icmp_sender: Sender<(Ipv4Addr, Vec<u8>)>,
    /// How long unacknowledged data waits before it is sent again.
    rto: Duration,
}

impl Slirp {
    pub fn new(cfg: SlirpConfig) -> Self {
        let (icmp_sender, icmp_replies) = mpsc::channel();
        Slirp {
            cfg,
            rx: VecDeque::new(),
            flows: HashMap::new(),
            ip_id: 1,
            next_seq: 0x1234_5678,
            dns_server: parse_resolver(),
            icmp_replies,
            icmp_sender,
            rto: TCP_RTO,
        }
    }

    pub fn guest_mac(&self) -> [u8; 6] {
        self.cfg.guest_mac
    }

    pub fn set_guest_mac(&mut self, mac: [u8; 6]) {
        self.cfg.guest_mac = mac;
    }

    /// Feed one Ethernet frame from the guest. Returns frames to deliver back.
    pub fn handle_frame(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if frame.len() < ETH_HEADER {
            return out;
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        match ethertype {
            ETH_ARP => self.handle_arp(frame, &mut out),
            ETH_IPV4 => self.handle_ipv4(frame, &mut out),
            ETH_IPV6 => { /* no IPv6 yet */ }
            _ => {}
        }
        out
    }

    /// Poll TCP flows for data/EOF and produce guest frames.
    /// Open host connections. Zero means no socket can deliver data, so the
    /// NAT thread can sleep longer between polls.
    pub fn active_flows(&self) -> usize {
        self.flows.len()
    }

    pub fn poll(&mut self) -> Vec<Vec<u8>> {
        let keys: Vec<FlowKey> = self.flows.keys().copied().collect();
        let rto = self.rto;
        // (key, flags, payload, seq, ack)
        let mut specs: Vec<(FlowKey, u8, Vec<u8>, u32, u32)> = Vec::new();
        let mut remove = Vec::new();

        for key in keys {
            let mut dead = false;
            if let Some(flow) = self.flows.get_mut(&key) {
                // Flush data that could not be written earlier.
                if !flow.pending_out.is_empty() {
                    match flow.stream.write(&flow.pending_out) {
                        Ok(n) => {
                            flow.pending_out.drain(..n);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => dead = true,
                    }
                }
                let mut buf = [0u8; TCP_MSS];
                while !flow.remote_fin && !dead {
                    let in_flight = flow.send_seq.wrapping_sub(flow.acked);
                    let room = TCP_IN_FLIGHT.min(flow.window).saturating_sub(in_flight);
                    if room == 0 {
                        // Wait for the guest to acknowledge (or open its
                        // window) before reading more from the remote end.
                        break;
                    }
                    let take = (room as usize).min(TCP_MSS);
                    match flow.stream.read(&mut buf[..take]) {
                        Ok(0) => {
                            specs.push((
                                key,
                                TCP_FIN | TCP_ACK | TCP_PSH,
                                Vec::new(),
                                flow.send_seq,
                                flow.recv_seq,
                            ));
                            flow.send_seq = flow.send_seq.wrapping_add(1);
                            flow.state = TcpState::Closing;
                            flow.remote_fin = true;
                            if flow.unacked.is_empty() {
                                flow.last_progress = Instant::now();
                            }
                        }
                        Ok(n) => {
                            if flow.unacked.is_empty() {
                                flow.last_progress = Instant::now();
                            }
                            flow.unacked.extend(&buf[..n]);
                            flow.last_activity = Instant::now();
                            specs.push((
                                key,
                                TCP_ACK | TCP_PSH,
                                buf[..n].to_vec(),
                                flow.send_seq,
                                flow.recv_seq,
                            ));
                            flow.send_seq = flow.send_seq.wrapping_add(n as u32);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => dead = true,
                    }
                }
                // Resend what the guest has not acknowledged: a frame can be
                // lost on the way (no buffer free, guest busy) and nothing
                // else would ever send it again.
                let outstanding = flow.send_seq != flow.acked;
                if outstanding && flow.last_progress.elapsed() >= rto {
                    if crate::env_flag!("SERIALS_TRACE_NET") {
                        eprintln!(
                            "slirp: retransmit to guest from {} ({} bytes unacked)",
                            flow.acked,
                            flow.unacked.len()
                        );
                    }
                    let mut seq = flow.acked;
                    let data: Vec<u8> = flow
                        .unacked
                        .iter()
                        .take(TCP_MSS * TCP_RETRANSMIT_SEGMENTS)
                        .copied()
                        .collect();
                    for chunk in data.chunks(TCP_MSS) {
                        specs.push((key, TCP_ACK | TCP_PSH, chunk.to_vec(), seq, flow.recv_seq));
                        seq = seq.wrapping_add(chunk.len() as u32);
                    }
                    if flow.remote_fin && flow.unacked.len() <= data.len() {
                        specs.push((
                            key,
                            TCP_FIN | TCP_ACK | TCP_PSH,
                            Vec::new(),
                            seq,
                            flow.recv_seq,
                        ));
                    }
                    flow.last_progress = Instant::now();
                }
                // Both directions closed and everything acknowledged, or
                // nothing heard for a long time.
                if (flow.guest_fin && flow.remote_fin && flow.send_seq == flow.acked)
                    || flow.last_activity.elapsed() >= TCP_IDLE
                {
                    dead = true;
                }
            }
            if dead {
                remove.push(key);
            }
        }

        for key in remove {
            self.flows.remove(&key);
        }
        let mut out = Vec::with_capacity(specs.len());
        for (key, flags, payload, seq, ack) in specs {
            out.push(self.build_tcp_frame(key, flags, &payload, seq, ack));
        }
        while let Ok((remote, icmp)) = self.icmp_replies.try_recv() {
            out.push(self.build_ip_frame(remote, self.cfg.guest_ip, IP_PROTO_ICMP, &icmp));
        }
        out
    }

    fn handle_arp(&mut self, frame: &[u8], out: &mut Vec<Vec<u8>>) {
        if frame.len() < ETH_HEADER + 28 {
            return;
        }
        let arp = &frame[ETH_HEADER..];
        if u16::from_be_bytes([arp[0], arp[1]]) != 1
            || u16::from_be_bytes([arp[2], arp[3]]) != ETH_IPV4
            || arp[4] != 6
            || arp[5] != 4
        {
            return;
        }
        let op = u16::from_be_bytes([arp[6], arp[7]]);
        if op != 1 {
            return;
        }
        let sha: [u8; 6] = arp[8..14].try_into().unwrap();
        let spa: [u8; 4] = arp[14..18].try_into().unwrap();
        let tpa = Ipv4Addr::new(arp[24], arp[25], arp[26], arp[27]);
        if tpa != self.cfg.gateway && tpa != self.cfg.dns {
            return;
        }

        let mut f = Vec::with_capacity(ETH_HEADER + 28);
        f.extend_from_slice(&sha);
        f.extend_from_slice(&self.cfg.host_mac);
        f.extend_from_slice(&ETH_ARP.to_be_bytes());
        f.extend_from_slice(&1u16.to_be_bytes()); // htype
        f.extend_from_slice(&ETH_IPV4.to_be_bytes()); // ptype
        f.push(6); // hlen
        f.push(4); // plen
        f.extend_from_slice(&2u16.to_be_bytes()); // reply
        f.extend_from_slice(&self.cfg.host_mac);
        f.extend_from_slice(&tpa.octets());
        f.extend_from_slice(&sha);
        f.extend_from_slice(&spa);
        out.push(f);
    }

    fn handle_ipv4(&mut self, frame: &[u8], out: &mut Vec<Vec<u8>>) {
        let ip = &frame[ETH_HEADER..];
        if ip.len() < 20 || (ip[0] >> 4) != 4 {
            return;
        }
        let ihl = ((ip[0] & 0x0f) as usize) * 4;
        if ihl < 20 || ip.len() < ihl {
            return;
        }
        let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
        if total_len < ihl || ip.len() < total_len {
            return;
        }
        let proto = ip[9];
        let src = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
        let dst = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
        let payload = &ip[ihl..total_len];

        match proto {
            IP_PROTO_UDP => self.handle_udp(src, dst, payload, out),
            IP_PROTO_ICMP => self.handle_icmp(src, dst, payload, out),
            IP_PROTO_TCP => self.handle_tcp(src, dst, payload, out),
            _ => {}
        }
    }

    fn handle_udp(&mut self, src: Ipv4Addr, _dst: Ipv4Addr, udp: &[u8], out: &mut Vec<Vec<u8>>) {
        if udp.len() < 8 {
            return;
        }
        let sport = u16::from_be_bytes([udp[0], udp[1]]);
        let dport = u16::from_be_bytes([udp[2], udp[3]]);
        let len = u16::from_be_bytes([udp[4], udp[5]]) as usize;
        if len < 8 || udp.len() < len {
            return;
        }
        let payload = &udp[8..len];

        if dport == 67 {
            if let Some(reply) = self.dhcp_reply(payload) {
                out.push(reply);
            }
            return;
        }
        if dport == 53 {
            if let Some(reply) = self.dns_query(sport, payload) {
                out.push(reply);
            }
            return;
        }
        let _ = src;
    }

    fn handle_icmp(&mut self, src: Ipv4Addr, dst: Ipv4Addr, icmp: &[u8], out: &mut Vec<Vec<u8>>) {
        if icmp.len() < 8 || icmp[0] != 8 {
            return;
        }
        if dst != self.cfg.gateway && dst != self.cfg.dns {
            // A real host: send the echo from an unprivileged ICMP socket on
            // its own thread and deliver the reply through `poll`.
            let request = icmp.to_vec();
            let replies = self.icmp_sender.clone();
            let _ = std::thread::Builder::new()
                .name("ping".into())
                .spawn(move || {
                    if let Some(reply) = ping(dst, &request) {
                        let _ = replies.send((dst, reply));
                    }
                });
            return;
        }
        let mut reply = icmp.to_vec();
        reply[0] = 0; // echo reply
        reply[2] = 0;
        reply[3] = 0;
        let sum = checksum(&reply);
        reply[2..4].copy_from_slice(&sum.to_be_bytes());
        out.push(self.build_ip_frame(dst, src, IP_PROTO_ICMP, &reply));
    }

    fn handle_tcp(&mut self, src: Ipv4Addr, dst: Ipv4Addr, tcp: &[u8], out: &mut Vec<Vec<u8>>) {
        if tcp.len() < 20 {
            return;
        }
        let sport = u16::from_be_bytes([tcp[0], tcp[1]]);
        let dport = u16::from_be_bytes([tcp[2], tcp[3]]);
        let seq = u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]);
        let data_off = (((tcp[12] >> 4) as usize) * 4).max(20);
        if tcp.len() < data_off {
            return;
        }
        let flags = tcp[13];
        let payload = &tcp[data_off..];
        let key = FlowKey {
            src_ip: src,
            src_port: sport,
            dst_ip: dst,
            dst_port: dport,
        };

        if flags & TCP_SYN != 0 && flags & TCP_ACK == 0 {
            if self.flows.contains_key(&key) {
                return;
            }
            // As in QEMU's user networking, the gateway stands for the host
            // itself: a guest-side test agent can reach host services that
            // listen on loopback. Replies keep the gateway as their source
            // because the flow key holds the guest's view of the address.
            let target = if dst == self.cfg.gateway {
                Ipv4Addr::LOCALHOST
            } else {
                dst
            };
            let addr = SocketAddrV4::new(target, dport);
            let stream =
                match TcpStream::connect_timeout(&SocketAddr::V4(addr), Duration::from_secs(3)) {
                    Ok(s) => {
                        if trace() {
                            eprintln!("slirp: tcp connect {dst}:{dport} ok");
                        }
                        s
                    }
                    Err(e) => {
                        if trace() {
                            eprintln!("slirp: tcp connect {dst}:{dport} failed: {e}");
                        }
                        out.push(self.build_rst(key, seq.wrapping_add(1)));
                        return;
                    }
                };
            let _ = stream.set_nonblocking(true);
            let send_seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(0x1000);
            let flow = TcpFlow {
                stream,
                state: TcpState::SynAckSent,
                send_seq,
                recv_seq: seq.wrapping_add(1),
                acked: send_seq.wrapping_add(1),
                pending_out: Vec::new(),
                unacked: VecDeque::new(),
                last_progress: Instant::now(),
                last_activity: Instant::now(),
                remote_fin: false,
                guest_fin: false,
                window: u32::from(u16::from_be_bytes([tcp[14], tcp[15]])),
            };
            self.flows.insert(key, flow);
            out.push(self.build_syn_ack(key, send_seq, seq.wrapping_add(1)));
            if let Some(f) = self.flows.get_mut(&key) {
                f.send_seq = f.send_seq.wrapping_add(1);
            }
            return;
        }

        if !self.flows.contains_key(&key) {
            if flags & TCP_RST == 0 {
                out.push(self.build_rst(key, seq));
            }
            return;
        }

        enum Action {
            None,
            Rst,
            Remove,
        }
        let mut action = Action::None;
        let mut reply: Option<(u32, u32)> = None;

        {
            let flow = self.flows.get_mut(&key).unwrap();
            if flags & TCP_RST != 0 {
                action = Action::Remove;
            } else {
                let guest_ack = u32::from_be_bytes([tcp[8], tcp[9], tcp[10], tcp[11]]);
                flow.last_activity = Instant::now();
                flow.window = u32::from(u16::from_be_bytes([tcp[14], tcp[15]]));
                if flags & TCP_ACK != 0 {
                    let advance = guest_ack.wrapping_sub(flow.acked);
                    if (advance as i32) > 0 {
                        let drained = (advance as usize).min(flow.unacked.len());
                        flow.unacked.drain(..drained);
                        flow.acked = guest_ack;
                        flow.last_progress = Instant::now();
                    }
                }
                if flags & TCP_SYN != 0 || flow.state == TcpState::SynAckSent {
                    flow.state = TcpState::Established;
                }
                // Only data the stream expects next is accepted. A segment
                // that starts before it is a retransmission (re-acknowledge
                // it, never deliver it twice); one that starts after it is
                // out of order (send a duplicate acknowledgement and let the
                // guest retransmit). A pure ACK is never acknowledged.
                let skip = flow.recv_seq.wrapping_sub(seq) as i32;
                let mut needs_ack = false;
                let mut fresh: &[u8] = &[];
                if skip < 0 {
                    needs_ack = !payload.is_empty() || flags & TCP_FIN != 0;
                } else {
                    let skip = skip as usize;
                    if skip < payload.len() {
                        fresh = &payload[skip..];
                    }
                    if !payload.is_empty() || flags & TCP_FIN != 0 {
                        needs_ack = true;
                    }
                }
                if !fresh.is_empty() {
                    flow.recv_seq = flow.recv_seq.wrapping_add(fresh.len() as u32);
                    flow.pending_out.extend_from_slice(fresh);
                    match flow.stream.write(&flow.pending_out) {
                        Ok(n) => {
                            flow.pending_out.drain(..n);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => action = Action::Rst,
                    }
                }
                if flags & TCP_FIN != 0
                    && seq.wrapping_add(payload.len() as u32) == flow.recv_seq
                    && !flow.guest_fin
                {
                    let _ = flow.stream.shutdown(Shutdown::Write);
                    flow.state = TcpState::Closing;
                    flow.guest_fin = true;
                    flow.recv_seq = flow.recv_seq.wrapping_add(1);
                }
                if needs_ack {
                    reply = Some((flow.send_seq, flow.recv_seq));
                }
            }
        }

        match action {
            Action::Remove => {
                self.flows.remove(&key);
                return;
            }
            Action::Rst => {
                self.flows.remove(&key);
                out.push(self.build_rst(key, seq));
                return;
            }
            Action::None => {}
        }
        if let Some((send_seq, recv_seq)) = reply {
            out.push(self.build_tcp_frame(key, TCP_ACK, &[], send_seq, recv_seq));
        }
    }

    fn build_rst(&mut self, key: FlowKey, ack: u32) -> Vec<u8> {
        self.build_tcp_frame(key, TCP_RST | TCP_ACK, &[], 0, ack)
    }

    /// The handshake reply. Without an MSS option the peer falls back to the
    /// RFC 879 default of 536 bytes, which capped guest uploads; the option
    /// documents the 1460 bytes of payload the link carries.
    fn build_syn_ack(&mut self, key: FlowKey, seq: u32, ack: u32) -> Vec<u8> {
        let mut tcp = Vec::with_capacity(24);
        tcp.extend_from_slice(&key.dst_port.to_be_bytes());
        tcp.extend_from_slice(&key.src_port.to_be_bytes());
        tcp.extend_from_slice(&seq.to_be_bytes());
        tcp.extend_from_slice(&ack.to_be_bytes());
        tcp.push(6 << 4); // data offset: 24 bytes with the MSS option
        tcp.push(TCP_SYN | TCP_ACK);
        tcp.extend_from_slice(&64240u16.to_be_bytes()); // window
        tcp.extend_from_slice(&0u16.to_be_bytes()); // checksum (patched below)
        tcp.extend_from_slice(&0u16.to_be_bytes()); // urgent
        tcp.extend_from_slice(&[2, 4, (TCP_MSS >> 8) as u8, TCP_MSS as u8]); // MSS
        let pseudo = pseudo_header(key.dst_ip, key.src_ip, IP_PROTO_TCP, tcp.len() as u16);
        let mut sum_data = pseudo;
        sum_data.extend_from_slice(&tcp);
        let sum = checksum(&sum_data);
        tcp[16..18].copy_from_slice(&sum.to_be_bytes());
        self.build_ip_frame(key.dst_ip, key.src_ip, IP_PROTO_TCP, &tcp)
    }

    fn build_tcp_frame(
        &mut self,
        key: FlowKey,
        flags: u8,
        payload: &[u8],
        seq: u32,
        ack: u32,
    ) -> Vec<u8> {
        let mut tcp = Vec::with_capacity(20 + payload.len());
        tcp.extend_from_slice(&key.dst_port.to_be_bytes()); // guest is the source
        tcp.extend_from_slice(&key.src_port.to_be_bytes());
        tcp.extend_from_slice(&seq.to_be_bytes());
        tcp.extend_from_slice(&ack.to_be_bytes());
        tcp.push(5 << 4); // data offset
        tcp.push(flags);
        tcp.extend_from_slice(&64240u16.to_be_bytes()); // window
        tcp.extend_from_slice(&0u16.to_be_bytes()); // checksum (patched below)
        tcp.extend_from_slice(&0u16.to_be_bytes()); // urgent
        tcp.extend_from_slice(payload);

        let pseudo = pseudo_header(key.dst_ip, key.src_ip, IP_PROTO_TCP, tcp.len() as u16);
        let mut sum_data = pseudo;
        sum_data.extend_from_slice(&tcp);
        let sum = checksum(&sum_data);
        tcp[16..18].copy_from_slice(&sum.to_be_bytes());

        self.build_ip_frame(key.dst_ip, key.src_ip, IP_PROTO_TCP, &tcp)
    }

    fn build_udp_frame(
        &mut self,
        src: Ipv4Addr,
        dst: Ipv4Addr,
        sport: u16,
        dport: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut udp = Vec::with_capacity(8 + payload.len());
        udp.extend_from_slice(&sport.to_be_bytes());
        udp.extend_from_slice(&dport.to_be_bytes());
        udp.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
        udp.extend_from_slice(&0u16.to_be_bytes()); // checksum optional in IPv4
        udp.extend_from_slice(payload);
        self.build_ip_frame(src, dst, IP_PROTO_UDP, &udp)
    }

    fn build_ip_frame(
        &mut self,
        src: Ipv4Addr,
        dst: Ipv4Addr,
        proto: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let total = 20 + payload.len();
        let mut ip = Vec::with_capacity(total);
        ip.push(0x45);
        ip.push(0);
        ip.extend_from_slice(&(total as u16).to_be_bytes());
        self.ip_id = self.ip_id.wrapping_add(1);
        ip.extend_from_slice(&self.ip_id.to_be_bytes());
        ip.extend_from_slice(&0u16.to_be_bytes()); // flags/frag
        ip.push(64); // ttl
        ip.push(proto);
        ip.extend_from_slice(&0u16.to_be_bytes()); // checksum
        ip.extend_from_slice(&src.octets());
        ip.extend_from_slice(&dst.octets());
        let sum = checksum(&ip);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());
        ip.extend_from_slice(payload);

        let mut frame = Vec::with_capacity(ETH_HEADER + ip.len());
        frame.extend_from_slice(&self.cfg.guest_mac);
        frame.extend_from_slice(&self.cfg.host_mac);
        frame.extend_from_slice(&ETH_IPV4.to_be_bytes());
        frame.extend_from_slice(&ip);
        // Ethernet pads to a 60-byte frame (64 with FCS). A pure TCP ACK is
        // 54 bytes, and the guest driver drops runt frames: uploads then
        // retransmitted every segment about seven times.
        while frame.len() < 60 {
            frame.push(0);
        }
        frame
    }

    fn dhcp_reply(&self, bootp: &[u8]) -> Option<Vec<u8>> {
        if bootp.len() < 240 || bootp[0] != 1 {
            return None;
        }
        let xid: [u8; 4] = bootp[4..8].try_into().ok()?;
        let chaddr: [u8; 6] = bootp[28..34].try_into().ok()?;
        let mut msg_type = 1u8; // DISCOVER
        if let Some(opts) = find_dhcp_options(bootp) {
            for (code, value) in opts {
                if code == 53 && !value.is_empty() {
                    msg_type = value[0];
                }
            }
        }
        let reply_type = match msg_type {
            1 => 2, // OFFER
            3 => 5, // ACK
            8 => 5, // INFORM -> ACK
            _ => return None,
        };

        let mut b = vec![0u8; 240];
        b[0] = 2; // BOOTREPLY
        b[1] = 1; // Ethernet
        b[2] = 6;
        b[4..8].copy_from_slice(&xid);
        b[10..12].copy_from_slice(&0u16.to_be_bytes()); // flags
        b[16..20].copy_from_slice(&self.cfg.guest_ip.octets()); // yiaddr
        b[20..24].copy_from_slice(&self.cfg.gateway.octets()); // siaddr
        b[28..34].copy_from_slice(&chaddr);
        b[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]); // magic cookie

        let mut opts = Vec::new();
        opts.extend_from_slice(&[53, 1, reply_type]);
        opts.extend_from_slice(&[54, 4]);
        opts.extend_from_slice(&self.cfg.gateway.octets());
        opts.extend_from_slice(&[51, 4]);
        opts.extend_from_slice(&self.cfg.lease_secs.to_be_bytes());
        opts.extend_from_slice(&[1, 4]);
        opts.extend_from_slice(&self.cfg.netmask.octets());
        opts.extend_from_slice(&[3, 4]);
        opts.extend_from_slice(&self.cfg.gateway.octets());
        opts.extend_from_slice(&[6, 4]);
        opts.extend_from_slice(&self.cfg.dns.octets());
        opts.extend_from_slice(&[28, 4]);
        opts.extend_from_slice(&self.cfg.broadcast.octets());
        opts.push(255);
        b.extend_from_slice(&opts);

        let mut frame = Vec::with_capacity(ETH_HEADER + 20 + 8 + b.len());
        frame.extend_from_slice(&chaddr);
        frame.extend_from_slice(&self.cfg.host_mac);
        frame.extend_from_slice(&ETH_IPV4.to_be_bytes());
        let udp = {
            let total = 8 + b.len();
            let mut u = Vec::with_capacity(total);
            u.extend_from_slice(&67u16.to_be_bytes());
            u.extend_from_slice(&68u16.to_be_bytes());
            u.extend_from_slice(&(total as u16).to_be_bytes());
            u.extend_from_slice(&0u16.to_be_bytes());
            u.extend_from_slice(&b);
            u
        };
        let mut ip = Vec::with_capacity(20 + udp.len());
        ip.push(0x45);
        ip.push(0);
        ip.extend_from_slice(&((20 + udp.len()) as u16).to_be_bytes());
        ip.extend_from_slice(&0u16.to_be_bytes());
        ip.extend_from_slice(&0u16.to_be_bytes());
        ip.push(64);
        ip.push(IP_PROTO_UDP);
        ip.extend_from_slice(&0u16.to_be_bytes());
        ip.extend_from_slice(&self.cfg.gateway.octets());
        ip.extend_from_slice(&Ipv4Addr::BROADCAST.octets());
        let sum = checksum(&ip);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());
        ip.extend_from_slice(&udp);
        frame.extend_from_slice(&ip);
        Some(frame)
    }

    fn dns_query(&mut self, guest_port: u16, query: &[u8]) -> Option<Vec<u8>> {
        let server = self
            .dns_server
            .or_else(|| Some(SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 53)))?;
        let sock = connected_udp(server)?;
        sock.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        sock.send(query).ok()?;
        let mut buf = [0u8; 1500];
        let received = sock.recv(&mut buf).map(|n| (n, server));
        if trace() {
            eprintln!(
                "slirp: dns {} via {server}: {}",
                dns_name(query),
                match &received {
                    Ok((n, _)) => format!("{n} byte reply"),
                    Err(e) => format!("no reply ({e})"),
                }
            );
        }
        let (n, _) = received.ok()?;
        Some(self.build_udp_frame(self.cfg.dns, self.cfg.guest_ip, 53, guest_port, &buf[..n]))
    }
}

/// A UDP socket connected to `server`. Connecting picks the local port, so
/// the App Sandbox's outbound-only network access is enough: an explicit
/// `bind` needs `com.apple.security.network.server`.
fn connected_udp(server: SocketAddrV4) -> Option<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    socket.connect(&SocketAddr::V4(server).into()).ok()?;
    Some(socket.into())
}

fn find_dhcp_options(bootp: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut i = 240usize;
    let mut out = Vec::new();
    while i < bootp.len() {
        let code = bootp[i];
        i += 1;
        if code == 255 {
            break;
        }
        if code == 0 {
            continue;
        }
        if i >= bootp.len() {
            break;
        }
        let len = bootp[i] as usize;
        i += 1;
        if i + len > bootp.len() {
            break;
        }
        out.push((code, &bootp[i..i + len]));
        i += len;
    }
    Some(out)
}

fn pseudo_header(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, len: u16) -> Vec<u8> {
    let mut p = Vec::with_capacity(12);
    p.extend_from_slice(&src.octets());
    p.extend_from_slice(&dst.octets());
    p.push(0);
    p.push(proto);
    p.extend_from_slice(&len.to_be_bytes());
    p
}

pub fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let (pairs, rest) = data.as_chunks::<2>();
    for pair in pairs {
        sum += u16::from_be_bytes(*pair) as u32;
    }
    if let [last] = rest {
        sum += (*last as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Sends one ICMP echo request to `dst` from an unprivileged ICMP datagram
/// socket (macOS allows these without root) and returns the echo reply, with
/// the guest's identifier and sequence number restored.
fn ping(dst: Ipv4Addr, request: &[u8]) -> Option<Vec<u8>> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let reply = (|| {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4)).ok()?;
        socket.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
        let to = SockAddr::from(SocketAddrV4::new(dst, 0));
        if socket.send_to(request, &to).ok()? != request.len() {
            return None;
        }
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 2048];
        // Replies from other hosts can arrive on the same socket; keep
        // reading until the one for this request or the timeout.
        for _ in 0..8 {
            let (n, _) = socket.recv_from(&mut buf).ok()?;
            // SAFETY: recv_from initialised the first n bytes.
            let data: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), n) };
            // The kernel hands back the IP header with the ICMP message.
            let ihl = if data.first().is_some_and(|b| b >> 4 == 4) {
                ((data[0] & 0x0f) as usize) * 4
            } else {
                0
            };
            let icmp = &data[ihl.min(data.len())..];
            if icmp.len() >= 8 && icmp[0] == 0 {
                let mut icmp = icmp.to_vec();
                icmp[4..8].copy_from_slice(&request[4..8]);
                icmp[2] = 0;
                icmp[3] = 0;
                let sum = checksum(&icmp);
                icmp[2..4].copy_from_slice(&sum.to_be_bytes());
                return Some(icmp);
            }
        }
        None
    })();
    if trace() {
        eprintln!(
            "slirp: ping {dst}: {}",
            if reply.is_some() { "reply" } else { "no reply" }
        );
    }
    reply
}

fn parse_resolver() -> Option<SocketAddrV4> {
    let text = std::fs::read_to_string("/etc/resolv.conf").ok()?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(addr) = line.strip_prefix("nameserver")
            && let Ok(ip) = addr.trim().parse::<Ipv4Addr>()
        {
            return Some(SocketAddrV4::new(ip, 53));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_self_validates() {
        let mut hdr = vec![
            0x45, 0, 0, 40, 0, 1, 0, 0, 64, 17, 0, 0, 10, 0, 2, 15, 10, 0, 2, 2,
        ];
        let sum = checksum(&hdr);
        hdr[10..12].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(checksum(&hdr), 0);
    }

    #[test]
    fn arp_reply_targets_requesting_mac() {
        let mut s = Slirp::new(SlirpConfig::default());
        let mut f = vec![0xff; 6];
        f.extend_from_slice(&s.cfg.guest_mac);
        f.extend_from_slice(&ETH_ARP.to_be_bytes());
        f.extend_from_slice(&1u16.to_be_bytes());
        f.extend_from_slice(&ETH_IPV4.to_be_bytes());
        f.extend_from_slice(&[6, 4, 0, 1]);
        f.extend_from_slice(&s.cfg.guest_mac);
        f.extend_from_slice(&[10, 0, 2, 15]);
        f.extend_from_slice(&[0; 6]);
        f.extend_from_slice(&[10, 0, 2, 2]);
        let out = s.handle_frame(&f);
        assert_eq!(out.len(), 1);
        assert_eq!(&out[0][0..6], &s.cfg.guest_mac);
        assert_eq!(&out[0][6..12], &s.cfg.host_mac);
        assert_eq!(u16::from_be_bytes([out[0][20], out[0][21]]), 2);
    }

    #[test]
    fn dhcp_discover_gets_offer() {
        let s = Slirp::new(SlirpConfig::default());
        let mut b = vec![0u8; 240];
        b[0] = 1;
        b[1] = 1;
        b[2] = 6;
        b[4..8].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        b[28..34].copy_from_slice(&s.cfg.guest_mac);
        b[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]);
        b.extend_from_slice(&[53, 1, 1, 255]);
        let reply = s.dhcp_reply(&b).expect("offer");
        // Ethernet + IPv4 + UDP + BOOTP
        assert_eq!(&reply[0..6], &s.cfg.guest_mac);
        let ip = &reply[ETH_HEADER..];
        assert_eq!(&ip[16..20], &Ipv4Addr::BROADCAST.octets());
        let udp = &ip[20..];
        assert_eq!(u16::from_be_bytes([udp[0], udp[1]]), 67);
        assert_eq!(u16::from_be_bytes([udp[2], udp[3]]), 68);
        let bootp = &udp[8..];
        assert_eq!(&bootp[16..20], &s.cfg.guest_ip.octets());
        assert!(bootp.windows(3).any(|w| w == [53, 1, 2]));
    }

    fn tcp_segment(
        sport: u16,
        dport: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut tcp = Vec::new();
        tcp.extend_from_slice(&sport.to_be_bytes());
        tcp.extend_from_slice(&dport.to_be_bytes());
        tcp.extend_from_slice(&seq.to_be_bytes());
        tcp.extend_from_slice(&ack.to_be_bytes());
        tcp.push(5 << 4);
        tcp.push(flags);
        tcp.extend_from_slice(&65535u16.to_be_bytes());
        tcp.extend_from_slice(&[0, 0, 0, 0]);
        tcp.extend_from_slice(payload);
        tcp
    }

    /// (flags, seq, ack, payload) of a TCP frame the NAT built for the guest.
    fn parse_tcp(frame: &[u8]) -> (u8, u32, u32, Vec<u8>) {
        // Ethernet pads short frames, so trust the IP header's length.
        let ip = &frame[ETH_HEADER..];
        let len = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        let tcp = &ip[20..len];
        (
            tcp[13],
            u32::from_be_bytes(tcp[4..8].try_into().unwrap()),
            u32::from_be_bytes(tcp[8..12].try_into().unwrap()),
            tcp[20..].to_vec(),
        )
    }

    struct Connection {
        slirp: Slirp,
        peer: std::net::TcpStream,
        key_ports: (u16, u16),
        guest_seq: u32,
        nat_seq: u32,
    }

    /// Opens a flow to a loopback listener and completes the handshake.
    fn connected() -> Connection {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut slirp = Slirp::new(SlirpConfig::default());
        let guest = slirp.cfg.guest_ip;
        let syn = tcp_segment(40000, port, 1000, 0, TCP_SYN, &[]);
        let mut out = Vec::new();
        slirp.handle_tcp(guest, Ipv4Addr::LOCALHOST, &syn, &mut out);
        assert_eq!(out.len(), 1);
        let (flags, nat_seq, ack, _) = parse_tcp(&out[0]);
        assert_eq!(flags, TCP_SYN | TCP_ACK);
        assert_eq!(ack, 1001);
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut c = Connection {
            slirp,
            peer,
            key_ports: (40000, port),
            guest_seq: 1001,
            nat_seq: nat_seq.wrapping_add(1),
        };
        // Handshake-completing ACK: nothing comes back.
        let ack = tcp_segment(40000, port, 1001, c.nat_seq, TCP_ACK, &[]);
        let mut out = Vec::new();
        c.slirp
            .handle_tcp(guest, Ipv4Addr::LOCALHOST, &ack, &mut out);
        assert!(out.is_empty(), "a pure ACK must not be acknowledged");
        c
    }

    impl Connection {
        fn send(&mut self, seq: u32, payload: &[u8]) -> Vec<Vec<u8>> {
            let (sport, dport) = self.key_ports;
            let guest = self.slirp.cfg.guest_ip;
            let segment = tcp_segment(sport, dport, seq, self.nat_seq, TCP_ACK | TCP_PSH, payload);
            let mut out = Vec::new();
            self.slirp
                .handle_tcp(guest, Ipv4Addr::LOCALHOST, &segment, &mut out);
            out
        }
    }

    #[test]
    fn data_is_delivered_once_and_retransmissions_are_reacknowledged() {
        use std::io::Read;
        let mut c = connected();
        let out = c.send(c.guest_seq, b"abc");
        assert_eq!(out.len(), 1);
        assert_eq!(parse_tcp(&out[0]).2, 1004);
        // The same segment again (the guest's ACK was lost): acknowledged
        // again, not written to the stream again.
        let out = c.send(c.guest_seq, b"abc");
        assert_eq!(out.len(), 1);
        assert_eq!(parse_tcp(&out[0]).2, 1004);
        // Out of order: a duplicate ACK for what was expected, no data.
        let out = c.send(2000, b"zzz");
        assert_eq!(out.len(), 1);
        assert_eq!(parse_tcp(&out[0]).2, 1004);
        let mut got = [0u8; 16];
        let n = c.peer.read(&mut got).unwrap();
        assert_eq!(&got[..n], b"abc");
        assert!(c.peer.read(&mut got).is_err(), "nothing else was delivered");
    }

    #[test]
    fn remote_data_is_split_to_the_mss_and_held_back_when_unacknowledged() {
        use std::io::Write;
        let mut c = connected();
        let big = vec![7u8; 100_000];
        c.peer.write_all(&big).unwrap();
        let mut frames = Vec::new();
        for _ in 0..100 {
            frames.extend(c.slirp.poll());
            std::thread::sleep(Duration::from_millis(5));
        }
        // Count each sequence number once: retransmissions repeat data.
        let mut by_seq = std::collections::BTreeMap::new();
        for frame in &frames {
            let (_, seq, _, payload) = parse_tcp(frame);
            assert!(payload.len() <= TCP_MSS, "segment of {}", payload.len());
            by_seq.insert(seq, payload.len());
        }
        let total: usize = by_seq.values().sum();
        // The window is capped, so the NAT stops well short of 100 KB until
        // the guest acknowledges.
        assert!(total > 0 && total <= 32 * 1024 + TCP_MSS, "sent {total}");
        let before = total;
        // Acknowledge everything sent so far; more arrives.
        let last = frames.last().map(|f| parse_tcp(f)).unwrap();
        let acked = last.1.wrapping_add(last.3.len() as u32);
        let (sport, dport) = c.key_ports;
        let guest = c.slirp.cfg.guest_ip;
        let ack = tcp_segment(sport, dport, c.guest_seq, acked, TCP_ACK, &[]);
        let mut out = Vec::new();
        c.slirp
            .handle_tcp(guest, Ipv4Addr::LOCALHOST, &ack, &mut out);
        assert!(out.is_empty());
        let mut more = 0usize;
        for _ in 0..100 {
            for frame in c.slirp.poll() {
                more += parse_tcp(&frame).3.len();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(more > 0, "after {before} bytes the flow never resumed");
    }

    #[test]
    fn echo_requests_to_real_hosts_are_forwarded_and_the_reply_comes_back() {
        let mut s = Slirp::new(SlirpConfig::default());
        let mut request = vec![8, 0, 0, 0, 0x12, 0x34, 0x00, 0x07];
        request.extend_from_slice(b"serials ping");
        let sum = checksum(&request);
        request[2..4].copy_from_slice(&sum.to_be_bytes());
        let mut out = Vec::new();
        s.handle_icmp(s.cfg.guest_ip, Ipv4Addr::LOCALHOST, &request, &mut out);
        assert!(out.is_empty(), "the reply is asynchronous");
        let mut reply = None;
        for _ in 0..200 {
            if let Some(frame) = s.poll().into_iter().next() {
                reply = Some(frame);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let frame = reply.expect("echo reply from 127.0.0.1");
        let ip = &frame[ETH_HEADER..];
        let len = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        assert_eq!(&ip[12..16], &Ipv4Addr::LOCALHOST.octets());
        assert_eq!(&ip[16..20], &s.cfg.guest_ip.octets());
        // Past the IP length is Ethernet padding, not ICMP.
        let icmp = &ip[20..len];
        assert_eq!(icmp[0], 0, "echo reply");
        assert_eq!(
            &icmp[4..8],
            &[0x12, 0x34, 0x00, 0x07],
            "id and sequence kept"
        );
        assert_eq!(checksum(icmp), 0);
        assert_eq!(&icmp[8..], b"serials ping");
    }

    #[test]
    fn unacknowledged_data_is_resent_after_a_timeout() {
        use std::io::Write;
        let mut c = connected();
        // No timeout while the original data is collected: a slow machine
        // must not turn a late poll into a retransmission.
        c.slirp.rto = Duration::from_secs(3600);
        c.peer.write_all(&[5u8; 3000]).unwrap();
        let mut first: Vec<Vec<u8>> = Vec::new();
        let start = Instant::now();
        while first.iter().map(|f| parse_tcp(f).3.len()).sum::<usize>() < 3000
            && start.elapsed() < Duration::from_secs(10)
        {
            first.extend(c.slirp.poll());
            std::thread::sleep(Duration::from_millis(5));
        }
        let original: Vec<(u32, usize)> = first
            .iter()
            .map(|f| {
                let (_, seq, _, payload) = parse_tcp(f);
                (seq, payload.len())
            })
            .collect();
        assert_eq!(original.iter().map(|(_, n)| n).sum::<usize>(), 3000);
        // No acknowledgement: after the timeout the same data is sent again.
        c.slirp.rto = TCP_RTO;
        std::thread::sleep(TCP_RTO + Duration::from_millis(50));
        let again = c.slirp.poll();
        assert!(!again.is_empty(), "nothing was retransmitted");
        let (seq, _, _, payload) = parse_tcp(&again[0]);
        let _ = seq;
        assert_eq!(parse_tcp(&again[0]).1, original[0].0);
        assert_eq!(payload.len(), original[0].1);
    }

    #[test]
    fn a_closed_flow_is_kept_until_the_guest_has_acknowledged_everything() {
        use std::io::Write;
        let mut c = connected();
        let (sport, dport) = c.key_ports;
        let guest = c.slirp.cfg.guest_ip;
        c.peer.write_all(b"hello").unwrap();
        drop(c.peer.try_clone().unwrap());
        c.peer.shutdown(Shutdown::Both).unwrap();
        let mut frames = Vec::new();
        for _ in 0..40 {
            frames.extend(c.slirp.poll());
            std::thread::sleep(Duration::from_millis(5));
        }
        let parsed: Vec<_> = frames.iter().map(|f| parse_tcp(f)).collect();
        let data = parsed.iter().find(|p| !p.3.is_empty()).expect("data");
        assert_eq!(data.3, b"hello");
        let fin = parsed.iter().find(|p| p.0 & TCP_FIN != 0).expect("FIN");
        let after_data = data.1.wrapping_add(5);
        // The guest acknowledges the data only: the flow must survive.
        let ack = tcp_segment(sport, dport, c.guest_seq, after_data, TCP_ACK, &[]);
        let mut out = Vec::new();
        c.slirp
            .handle_tcp(guest, Ipv4Addr::LOCALHOST, &ack, &mut out);
        assert!(out.is_empty());
        assert_eq!(c.slirp.flows.len(), 1);
        // It acknowledges the FIN and closes its own side: now it can go.
        let fin_ack = tcp_segment(
            sport,
            dport,
            c.guest_seq,
            fin.1.wrapping_add(1),
            TCP_ACK | TCP_FIN,
            &[],
        );
        c.slirp
            .handle_tcp(guest, Ipv4Addr::LOCALHOST, &fin_ack, &mut out);
        assert_eq!(out.len(), 1, "the guest's FIN is acknowledged");
        let _ = c.slirp.poll();
        assert!(c.slirp.flows.is_empty());
    }

    #[test]
    fn data_in_flight_never_exceeds_the_guests_window() {
        use std::io::Write;
        let mut c = connected();
        let (sport, dport) = c.key_ports;
        let guest = c.slirp.cfg.guest_ip;
        // The guest's buffer is nearly full: a 3000-byte window.
        let mut ack = tcp_segment(sport, dport, c.guest_seq, c.nat_seq, TCP_ACK, &[]);
        ack[14..16].copy_from_slice(&3000u16.to_be_bytes());
        let mut out = Vec::new();
        c.slirp
            .handle_tcp(guest, Ipv4Addr::LOCALHOST, &ack, &mut out);
        // Nothing is resent however long the polling takes on a slow machine.
        c.slirp.rto = Duration::from_secs(3600);
        c.peer.write_all(&vec![5u8; 20_000]).unwrap();
        let mut sent = 0;
        for _ in 0..20 {
            for frame in c.slirp.poll() {
                sent += parse_tcp(&frame).3.len();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sent, 3000, "only the window's worth goes out");
    }
    /// The gateway address is the host: a SYN to 10.0.2.2 connects to a
    /// loopback listener, and the SYN-ACK comes back from the gateway.
    #[test]
    fn gateway_reaches_host_loopback() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut slirp = Slirp::new(SlirpConfig::default());
        let (guest, gateway) = (slirp.cfg.guest_ip, slirp.cfg.gateway);
        let syn = tcp_segment(40001, port, 7, 0, TCP_SYN, &[]);
        let mut out = Vec::new();
        slirp.handle_tcp(guest, gateway, &syn, &mut out);
        assert_eq!(out.len(), 1);
        let (flags, _, ack, _) = parse_tcp(&out[0]);
        assert_eq!(flags, TCP_SYN | TCP_ACK);
        assert_eq!(ack, 8);
        let ip = &out[0][ETH_HEADER..];
        assert_eq!(&ip[12..16], &gateway.octets(), "source is the gateway");
        assert_eq!(&ip[16..20], &guest.octets());
        listener.accept().unwrap();
    }
}
