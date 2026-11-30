//! The live take-over link: a direct, encrypted WebRTC data channel from this
//! Mac to the phone (or computer) looking at the takeover.
//!
//! The phone makes the offer (with its data channel) and FeedHQ carries it to
//! the Mac in the takeover check-in; Billable answers with [`Link::answer`].
//! Once the channel is open, pictures of Chrome go straight to the phone as
//! they change and taps come straight back, with no FeedHQ round trip. If the
//! two can't reach each other (some mobile networks), the takeover simply
//! keeps working through FeedHQ.
//!
//! Pictures go as binary messages in pieces of [`PIECE`] bytes, each with a
//! 12-byte header: `F`, a version byte, the picture's number (u32), the
//! piece's index and count (u16 each) and the picture's width (u16), all big
//! endian; the picture's height follows in the first piece only after the
//! header (u16). Inputs come back as text messages: one JSON input each, as
//! in the check-in (`{"t":"tap","x":0.4,"y":0.6}`).

use std::{
    net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    time::{Duration, Instant},
};

use serde_json::Value;
use str0m::{
    change::SdpOffer,
    channel::ChannelId,
    net::{Protocol, Receive},
    Candidate, Event, IceConnectionState, Input, Output, Rtc,
};

/// Bytes of picture per message (well under every browser's message limit).
pub const PIECE: usize = 16_000;
/// Don't queue more than this: a newer picture replaces one not yet sent.
const BACKLOG: usize = 384_000;
/// Give up when the channel hasn't opened by then.
const OPEN_WITHIN: Duration = Duration::from_secs(20);
const STUN: &str = "stun.l.google.com:19302";

enum Out {
    Frame(Vec<u8>, u16, u16),
    Close,
}

/// One link to one phone. Dropping it closes the link.
pub struct Link {
    tx: Sender<Out>,
    inputs: Receiver<Value>,
    open: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
}

impl Link {
    /// Answer the phone's offer: the link (connecting in the background) and
    /// the SDP answer to send back through FeedHQ.
    pub fn answer(offer: &str) -> Result<(Link, String), String> {
        Self::answer_with(offer, true)
    }

    pub(crate) fn answer_with(offer: &str, stun: bool) -> Result<(Link, String), String> {
        if offer.len() > 20_000 {
            return Err("That offer is too long.".into());
        }
        let offer =
            SdpOffer::from_sdp_string(offer).map_err(|e| format!("That offer isn't right: {e}"))?;
        let ip = lan_ip().ok_or("This Mac isn't on a network.")?;
        let socket = UdpSocket::bind(SocketAddr::new(ip, 0)).map_err(|e| e.to_string())?;
        let local = socket.local_addr().map_err(|e| e.to_string())?;
        let mut rtc = Rtc::builder().build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|e| e.to_string())?);
        // Our address as the internet sees it, for a phone that isn't on this Wi-Fi.
        if stun {
            if let Some(public) = reflexive(&socket) {
                if public != local {
                    if let Ok(c) = Candidate::server_reflexive(public, local, "udp") {
                        rtc.add_local_candidate(c);
                    }
                }
            }
        }
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| format!("Couldn't answer the phone: {e}"))?;
        let (tx, rx) = mpsc::channel();
        let (in_tx, inputs) = mpsc::channel();
        let open = Arc::new(AtomicBool::new(false));
        let dead = Arc::new(AtomicBool::new(false));
        let (o, d) = (open.clone(), dead.clone());
        std::thread::Builder::new()
            .name("takeover-link".into())
            .spawn(move || {
                drive(rtc, socket, rx, in_tx, &o);
                o.store(false, Ordering::SeqCst);
                d.store(true, Ordering::SeqCst);
            })
            .map_err(|e| e.to_string())?;
        Ok((
            Link {
                tx,
                inputs,
                open,
                dead,
            },
            answer.to_sdp_string(),
        ))
    }

    /// The phone is connected and listening.
    pub fn open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    /// The link is gone (it failed, or the phone left).
    pub fn dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    /// Send a picture (a newer one replaces any not yet on its way).
    pub fn send(&self, jpeg: Vec<u8>, w: u32, h: u32) {
        let _ = self.tx.send(Out::Frame(
            jpeg,
            w.min(u16::MAX as u32) as u16,
            h.min(u16::MAX as u32) as u16,
        ));
    }

    /// The inputs that came in since the last call.
    pub fn inputs(&self) -> Vec<Value> {
        self.inputs.try_iter().collect()
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.tx.send(Out::Close);
    }
}

/// The pieces of one picture, each a message.
pub fn pieces(n: u32, jpeg: &[u8], w: u16, h: u16) -> Vec<Vec<u8>> {
    let chunks: Vec<&[u8]> = if jpeg.is_empty() {
        vec![&[][..]]
    } else {
        jpeg.chunks(PIECE).collect()
    };
    let count = chunks.len().min(u16::MAX as usize) as u16;
    chunks
        .iter()
        .take(count as usize)
        .enumerate()
        .map(|(i, part)| {
            let mut m = Vec::with_capacity(part.len() + 14);
            m.push(b'F');
            m.push(1);
            m.extend_from_slice(&n.to_be_bytes());
            m.extend_from_slice(&(i as u16).to_be_bytes());
            m.extend_from_slice(&count.to_be_bytes());
            m.extend_from_slice(&w.to_be_bytes());
            if i == 0 {
                m.extend_from_slice(&h.to_be_bytes());
            }
            m.extend_from_slice(part);
            m
        })
        .collect()
}

fn drive(
    mut rtc: Rtc,
    socket: UdpSocket,
    rx: Receiver<Out>,
    inputs: Sender<Value>,
    open: &AtomicBool,
) {
    let started = Instant::now();
    let local = match socket.local_addr() {
        Ok(a) => a,
        Err(_) => return,
    };
    let mut cid: Option<ChannelId> = None;
    // The picture waiting to go, and the queue of its pieces going now.
    let mut next: Option<(Vec<u8>, u16, u16)> = None;
    let mut going: std::collections::VecDeque<Vec<u8>> = Default::default();
    let mut n: u32 = 0;
    let mut buf = vec![0u8; 2000];
    loop {
        // What the takeover wants.
        loop {
            match rx.try_recv() {
                Ok(Out::Frame(f, w, h)) => next = Some((f, w, h)),
                Ok(Out::Close) | Err(mpsc::TryRecvError::Disconnected) => {
                    rtc.disconnect();
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if let Some(id) = cid {
            if let Some(mut ch) = rtc.channel(id) {
                // Start the newest picture once the last one is all on its way.
                if going.is_empty() && ch.buffered_amount() < BACKLOG {
                    if let Some((f, w, h)) = next.take() {
                        n = n.wrapping_add(1);
                        going.extend(pieces(n, &f, w, h));
                    }
                }
                while let Some(p) = going.front() {
                    if ch.buffered_amount() >= BACKLOG {
                        break;
                    }
                    match ch.write(true, p) {
                        Ok(true) => {
                            going.pop_front();
                        }
                        Ok(false) => break,
                        Err(_) => return,
                    }
                }
            }
        }
        // Drain the engine.
        let deadline = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(t)) => {
                    let _ = socket.send_to(&t.contents, t.destination);
                }
                Ok(Output::Event(e)) => match e {
                    Event::ChannelOpen(id, _) => {
                        cid = Some(id);
                        open.store(true, Ordering::SeqCst);
                    }
                    Event::ChannelData(d) => {
                        if !d.binary && d.data.len() <= 4_000 {
                            if let Ok(v) = serde_json::from_slice::<Value>(&d.data) {
                                if v.is_object() && inputs.send(v).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Event::ChannelClose(_)
                    | Event::IceConnectionStateChange(IceConnectionState::Disconnected) => return,
                    _ => {}
                },
                Err(_) => return,
            }
        };
        if !rtc.is_alive() || (cid.is_none() && started.elapsed() > OPEN_WITHIN) {
            return;
        }
        // Wait for the network, the next deadline, or (at most 4 ms) a new picture.
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), Duration::from_millis(4));
        let _ = socket.set_read_timeout(Some(wait));
        buf.resize(2000, 0);
        let input = match socket.recv_from(&mut buf) {
            Ok((len, source)) => {
                let Ok(contents) = buf[..len].try_into() else {
                    continue;
                };
                Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents,
                    },
                )
            }
            Err(_) => Input::Timeout(Instant::now()),
        };
        if rtc.handle_input(input).is_err() {
            return;
        }
    }
}

/// This Mac's address on its network (the one it would use to reach the internet).
fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    // No packet is sent: this only picks the route.
    s.connect("8.8.8.8:80").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified())
        .then_some(ip)
        .or_else(|| Some(IpAddr::from([127, 0, 0, 1])))
}

/// Ask a STUN server what address this socket has on the internet.
fn reflexive(socket: &UdpSocket) -> Option<SocketAddr> {
    let server = STUN.to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)?;
    let mut id = [0u8; 12];
    getrandom::fill(&mut id).ok()?;
    let mut req = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xA4, 0x42];
    req.extend_from_slice(&id);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(400)));
    let mut buf = [0u8; 600];
    for _ in 0..2 {
        socket.send_to(&req, server).ok()?;
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            let Ok((len, from)) = socket.recv_from(&mut buf) else {
                break;
            };
            if from == server {
                if let Some(a) = parse_binding_reply(&buf[..len], &id) {
                    return Some(a);
                }
            }
        }
    }
    None
}

/// The XOR-MAPPED-ADDRESS (IPv4) in a STUN binding success reply.
pub(crate) fn parse_binding_reply(m: &[u8], id: &[u8; 12]) -> Option<SocketAddr> {
    if m.len() < 20
        || m[0..2] != [0x01, 0x01]
        || m[4..8] != [0x21, 0x12, 0xA4, 0x42]
        || &m[8..20] != id
    {
        return None;
    }
    let len = u16::from_be_bytes([m[2], m[3]]) as usize;
    let body = m.get(20..20 + len)?;
    let mut i = 0;
    while i + 4 <= body.len() {
        let kind = u16::from_be_bytes([body[i], body[i + 1]]);
        let alen = u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize;
        let v = body.get(i + 4..i + 4 + alen)?;
        if kind == 0x0020 && alen >= 8 && v[1] == 0x01 {
            let port = u16::from_be_bytes([v[2], v[3]]) ^ 0x2112;
            let ip = [v[4] ^ 0x21, v[5] ^ 0x12, v[6] ^ 0xA4, v[7] ^ 0x42];
            return Some(SocketAddr::from((ip, port)));
        }
        i += 4 + alen.div_ceil(4) * 4;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use str0m::change::SdpAnswer;

    #[test]
    fn pictures_go_in_numbered_pieces() {
        let jpeg: Vec<u8> = (0..40_000u32).map(|i| i as u8).collect();
        let p = pieces(7, &jpeg, 1040, 1390);
        assert_eq!(p.len(), 3);
        assert_eq!(&p[0][..2], b"F\x01");
        assert_eq!(u32::from_be_bytes(p[0][2..6].try_into().unwrap()), 7);
        assert_eq!(u16::from_be_bytes(p[2][6..8].try_into().unwrap()), 2);
        assert_eq!(u16::from_be_bytes(p[0][8..10].try_into().unwrap()), 3);
        assert_eq!(u16::from_be_bytes(p[0][10..12].try_into().unwrap()), 1040);
        assert_eq!(u16::from_be_bytes(p[0][12..14].try_into().unwrap()), 1390);
        let mut back = p[0][14..].to_vec();
        back.extend_from_slice(&p[1][12..]);
        back.extend_from_slice(&p[2][12..]);
        assert_eq!(back, jpeg);
    }

    #[test]
    fn reads_a_stun_reply() {
        let id = [7u8; 12];
        let mut m = vec![0x01, 0x01, 0x00, 0x0c, 0x21, 0x12, 0xA4, 0x42];
        m.extend_from_slice(&id);
        // XOR-MAPPED-ADDRESS 203.0.113.5:54321
        let port = 54321u16 ^ 0x2112;
        m.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        m.extend_from_slice(&port.to_be_bytes());
        m.extend_from_slice(&[203 ^ 0x21, 0x12, 113 ^ 0xA4, 5 ^ 0x42]);
        assert_eq!(
            parse_binding_reply(&m, &id),
            Some("203.0.113.5:54321".parse().unwrap())
        );
        assert_eq!(parse_binding_reply(&m, &[8u8; 12]), None);
    }

    #[test]
    fn a_bad_offer_is_refused() {
        assert!(Link::answer_with("not sdp", false).is_err());
    }

    /// A browser stand-in: offers a data channel, takes the answer, and
    /// reassembles a picture and sends a tap, all over loopback.
    #[test]
    fn a_picture_and_a_tap_cross_the_link() {
        let socket = UdpSocket::bind(SocketAddr::new(lan_ip().unwrap(), 0)).unwrap();
        let local = socket.local_addr().unwrap();
        let mut phone = Rtc::builder().build(Instant::now());
        phone.add_local_candidate(Candidate::host(local, "udp").unwrap());
        let mut change = phone.sdp_api();
        let cid = change.add_channel("take".into());
        let (offer, pending) = change.apply().unwrap();
        let (link, answer) = Link::answer_with(&offer.to_sdp_string(), false).unwrap();
        phone
            .sdp_api()
            .accept_answer(pending, SdpAnswer::from_sdp_string(&answer).unwrap())
            .unwrap();

        let jpeg: Vec<u8> = (0..50_000u32).map(|i| (i * 7) as u8).collect();
        let mut got: Vec<Vec<u8>> = Vec::new();
        let mut sent_tap = false;
        let mut sent_frame = false;
        let mut taps: Vec<Value> = Vec::new();
        let mut buf = vec![0u8; 2000];
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until {
            if link.open() && !sent_frame {
                link.send(jpeg.clone(), 1040, 1390);
                sent_frame = true;
            }
            if !sent_tap {
                if let Some(mut ch) = phone.channel(cid) {
                    sent_tap = ch
                        .write(false, br#"{"t":"tap","x":0.25,"y":0.5}"#)
                        .unwrap_or(false);
                }
            }
            let deadline = loop {
                match phone.poll_output().unwrap() {
                    Output::Timeout(t) => break t,
                    Output::Transmit(t) => {
                        socket.send_to(&t.contents, t.destination).unwrap();
                    }
                    Output::Event(Event::ChannelData(d)) => got.push(d.data),
                    Output::Event(_) => {}
                }
            };
            taps.extend(link.inputs());
            if got.len() == 4 && !taps.is_empty() {
                break;
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .clamp(Duration::from_millis(1), Duration::from_millis(20));
            socket.set_read_timeout(Some(wait)).unwrap();
            buf.resize(2000, 0);
            let input = match socket.recv_from(&mut buf) {
                Ok((len, source)) => Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents: buf[..len].try_into().unwrap(),
                    },
                ),
                Err(_) => Input::Timeout(Instant::now()),
            };
            phone.handle_input(input).unwrap();
        }
        assert_eq!(got.len(), 4, "all four pieces arrive");
        let mut back = got[0][14..].to_vec();
        for p in &got[1..] {
            back.extend_from_slice(&p[12..]);
        }
        assert_eq!(back, jpeg);
        assert_eq!(taps.len(), 1);
        assert_eq!(taps[0]["t"], "tap");
        drop(link);
    }
}
