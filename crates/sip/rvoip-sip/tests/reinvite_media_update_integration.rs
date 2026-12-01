//! Inbound re-INVITEs on an established dialog.
//!
//! A loopback UAC establishes a call, then sends a re-INVITE. The tests cover
//! the public [`Event::ReinviteReceived`] notification and the media effect of
//! both offer-bearing and late-offer (no SDP, answer in the ACK) re-INVITEs:
//! the RTP stream is re-pointed to the address the peer's SDP names. Nothing
//! here uses a fixed port: SIP and RTP sockets are bound on port 0.

use std::time::Duration;

use rvoip_media_core::types::AudioFrame;
use rvoip_sip::api::unified::Config;
use rvoip_sip::{Event, SessionHandle, StreamPeer};
use tokio::net::UdpSocket;

#[path = "support/free_port.rs"]
mod free_port;
use free_port::{probe_udp_port, retry_address_in_use};

const DEADLINE: Duration = Duration::from_secs(10);
const CALL_ID: &str = "reinvite-media-test";

async fn start_server() -> (StreamPeer, u16) {
    retry_address_in_use("start the answering peer", || {
        let port = probe_udp_port();
        async move {
            StreamPeer::with_config(Config::local("answerer", port))
                .await
                .map(|peer| (peer, port))
        }
    })
    .await
}

/// What the UAC saw in a response.
#[derive(Debug)]
struct Reply {
    status: u16,
    body: String,
    to: String,
    contact: String,
}

/// A scripted UAC: one SIP socket and two RTP sockets (`rtp[0]` for the
/// initial offer, `rtp[1]` for the peer a re-INVITE moves the media to).
struct Uac {
    sip: UdpSocket,
    rtp: [UdpSocket; 2],
    server: std::net::SocketAddr,
    /// Offer `sendrecv` instead of `recvonly` (tests that need the engine to
    /// accept the peer's RTP).
    duplex: bool,
}

impl Uac {
    async fn new(server_port: u16) -> Self {
        let bind = || async { UdpSocket::bind("127.0.0.1:0").await.expect("socket") };
        Self {
            sip: bind().await,
            rtp: [bind().await, bind().await],
            server: format!("127.0.0.1:{server_port}").parse().unwrap(),
            duplex: false,
        }
    }

    fn sip_port(&self) -> u16 {
        self.sip.local_addr().unwrap().port()
    }

    /// A `recvonly` PCMU offer or answer naming `rtp[index]`.
    fn sdp(&self, index: usize, version: u32) -> String {
        let direction = if self.duplex { "sendrecv" } else { "recvonly" };
        format!(
            "v=0\r\no=uac 1 {version} IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             m=audio {} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na={direction}\r\n",
            self.rtp[index].local_addr().unwrap().port()
        )
    }

    async fn read_reply(&self, cseq: u32) -> Reply {
        tokio::time::timeout(DEADLINE, async {
            let mut buf = vec![0u8; 65_535];
            loop {
                let (n, _) = self.sip.recv_from(&mut buf).await.expect("SIP recv");
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let status: u16 = text
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                if !text.starts_with("SIP/2.0") || status < 200 {
                    continue;
                }
                let header = |name: &str| {
                    text.lines()
                        .find(|l| l.to_ascii_lowercase().starts_with(name))
                        .map(|l| l[name.len()..].trim().to_string())
                        .unwrap_or_default()
                };
                if !header("cseq:").starts_with(&cseq.to_string()) {
                    continue;
                }
                return Reply {
                    status,
                    to: header("to:"),
                    contact: header("contact:"),
                    body: text.split("\r\n\r\n").nth(1).unwrap_or("").to_string(),
                };
            }
        })
        .await
        .expect("final response")
    }

    async fn ack(&self, reply: &Reply, cseq: u32, body: Option<&str>) {
        let contact = reply.contact.trim_matches(|c| c == '<' || c == '>');
        let (content, body) = match body {
            Some(sdp) => ("Content-Type: application/sdp\r\n", sdp),
            None => ("", ""),
        };
        let ack = format!(
            "ACK {contact} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{port};branch=z9hG4bK-reinv-ack{cseq};rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: {to}\r\n\
             Call-ID: {CALL_ID}\r\n\
             CSeq: {cseq} ACK\r\n\
             Max-Forwards: 70\r\n\
             {content}Content-Length: {len}\r\n\r\n{body}",
            port = self.sip_port(),
            to = reply.to,
            len = body.len(),
        );
        self.sip
            .send_to(ack.as_bytes(), self.server)
            .await
            .expect("send ACK");
    }

    /// Establish the call with an offer naming `rtp[0]`.
    async fn invite(&self) -> Reply {
        let sdp = self.sdp(0, 1);
        let wire = format!(
            "INVITE sip:obs@{server} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{port};branch=z9hG4bK-reinv;rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: <sip:obs@{server}>\r\n\
             Call-ID: {CALL_ID}\r\n\
             CSeq: 1 INVITE\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:uac@127.0.0.1:{port}>\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {len}\r\n\r\n{sdp}",
            server = self.server,
            port = self.sip_port(),
            len = sdp.len(),
        );
        self.sip
            .send_to(wire.as_bytes(), self.server)
            .await
            .expect("send INVITE");
        let reply = self.read_reply(1).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        self.ack(&reply, 1, None).await;
        reply
    }

    /// Send a re-INVITE (CSeq 2) carrying `X-Test-Seq: 2` and `sdp`; the final
    /// response.
    async fn reinvite(&self, established: &Reply, sdp: Option<&str>) -> Reply {
        let contact = established.contact.trim_matches(|c| c == '<' || c == '>');
        let (content, body) = match sdp {
            Some(sdp) => ("Content-Type: application/sdp\r\n", sdp),
            None => ("", ""),
        };
        let wire = format!(
            "INVITE {contact} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{port};branch=z9hG4bK-reinv2;rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: {to}\r\n\
             Call-ID: {CALL_ID}\r\n\
             CSeq: 2 INVITE\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:uac@127.0.0.1:{port}>\r\n\
             X-Test-Seq: 2\r\n\
             {content}Content-Length: {len}\r\n\r\n{body}",
            port = self.sip_port(),
            to = established.to,
            len = body.len(),
        );
        self.sip
            .send_to(wire.as_bytes(), self.server)
            .await
            .expect("send re-INVITE");
        let reply = self.read_reply(2).await;
        // RFC 3261 §13.3.1.4: the 2xx to a re-INVITE carries a Contact too,
        // and it is the same target as the initial 200's.
        assert!(
            reply.contact.contains("sip:"),
            "the re-INVITE 200 has no Contact: {reply:?}"
        );
        assert_eq!(reply.contact, established.contact);
        reply
    }
}

/// Wait for the next [`Event::ReinviteReceived`].
async fn next_reinvite(server: &mut StreamPeer) -> Event {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let event = server.next_event().await.expect("event stream open");
            if matches!(event, Event::ReinviteReceived { .. }) {
                return event;
            }
        }
    })
    .await
    .expect("ReinviteReceived event")
}

async fn established() -> (StreamPeer, SessionHandle, Uac, Reply) {
    established_with(false).await
}

async fn established_with(duplex: bool) -> (StreamPeer, SessionHandle, Uac, Reply) {
    let (mut server, port) = start_server().await;
    let mut uac = Uac::new(port).await;
    uac.duplex = duplex;
    let answerer = tokio::spawn(async move {
        let incoming = tokio::time::timeout(DEADLINE, server.wait_for_incoming())
            .await
            .expect("INVITE arrives")
            .expect("incoming call");
        let call = incoming.accept().await.expect("accept");
        (server, call)
    });
    let reply = uac.invite().await;
    let (server, call) = answerer.await.unwrap();
    (server, call, uac, reply)
}

/// Keep sending a tone on the call until the task is aborted.
fn feed_forever(call: &SessionHandle) -> tokio::task::JoinHandle<()> {
    let call = call.clone();
    tokio::spawn(async move {
        let (sender, _receiver) = call.audio().await.expect("audio").split();
        for i in 0u32.. {
            let frame = AudioFrame::new(vec![1000i16; 160], 8_000, 1, i.wrapping_mul(160));
            if sender.send(frame).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
}

async fn packets(socket: &UdpSocket, count: usize) {
    let mut buf = vec![0u8; 2048];
    tokio::time::timeout(DEADLINE, async {
        for _ in 0..count {
            socket.recv_from(&mut buf).await.expect("RTP recv");
        }
    })
    .await
    .expect("RTP packets arrive");
}

fn drain(socket: &UdpSocket) {
    let mut buf = vec![0u8; 2048];
    while socket.try_recv_from(&mut buf).is_ok() {}
}

/// Audio flows to `rtp[1]` and, once the old socket is drained, no longer to
/// `rtp[0]`.
async fn assert_moved_to_new_port(uac: &Uac) {
    packets(&uac.rtp[1], 5).await;
    drain(&uac.rtp[0]);
    packets(&uac.rtp[1], 10).await;
    let mut buf = vec![0u8; 2048];
    assert!(
        uac.rtp[0].try_recv_from(&mut buf).is_err(),
        "audio still arrives on the old port"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reinvite_event_carries_headers() {
    let (mut server, call, uac, established) = established().await;
    let offer = uac.sdp(1, 2);
    let reply = uac.reinvite(&established, Some(&offer)).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    uac.ack(&reply, 2, None).await;

    match next_reinvite(&mut server).await {
        Event::ReinviteReceived {
            call_id,
            headers,
            sdp,
            request,
        } => {
            assert_eq!(&call_id, call.id());
            assert_eq!(headers.get("x-test-seq").map(String::as_str), Some("2"));
            assert_eq!(request.method, rvoip_sip_core::types::Method::Invite);
            assert_eq!(sdp.as_deref(), Some(offer.as_str()));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_offer_reinvite_event_has_no_sdp() {
    let (mut server, _call, uac, established) = established().await;
    let reply = uac.reinvite(&established, None).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    uac.ack(&reply, 2, Some(&uac.sdp(1, 2))).await;
    match next_reinvite(&mut server).await {
        Event::ReinviteReceived { headers, sdp, .. } => {
            assert_eq!(headers.get("x-test-seq").map(String::as_str), Some("2"));
            assert_eq!(sdp, None);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_offer_reinvite_answered_with_offer_and_ack_sdp_applied() {
    let (_server, call, uac, established) = established().await;
    let feeder = feed_forever(&call);
    packets(&uac.rtp[0], 5).await;

    let reply = uac.reinvite(&established, None).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(reply.body.contains("m=audio"), "200 carries an offer");
    // A fresh offer: same session id, higher version than the initial answer.
    let origin = |sdp: &str| {
        let line = sdp.lines().find(|l| l.starts_with("o=")).expect("o= line");
        let fields: Vec<&str> = line.split_whitespace().collect();
        (fields[1].to_string(), fields[2].parse::<u64>().unwrap())
    };
    let (initial_id, initial_version) = origin(&established.body);
    let (offer_id, offer_version) = origin(&reply.body);
    assert_eq!(offer_id, initial_id, "same SDP session");
    assert!(
        offer_version > initial_version,
        "a stale SDP would repeat the initial version: {initial_version} vs {offer_version}"
    );
    assert!(
        reply.body.contains("o=") && reply.body.contains("RTP/AVP"),
        "{}",
        reply.body
    );
    uac.ack(&reply, 2, Some(&uac.sdp(1, 2))).await;

    assert_moved_to_new_port(&uac).await;
    feeder.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offer_reinvite_repoints_rtp() {
    let (_server, call, uac, established) = established().await;
    let feeder = feed_forever(&call);
    packets(&uac.rtp[0], 5).await;

    let reply = uac.reinvite(&established, Some(&uac.sdp(1, 2))).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    uac.ack(&reply, 2, None).await;

    assert_moved_to_new_port(&uac).await;
    feeder.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_offer_ack_without_sdp_keeps_media() {
    let (_server, call, uac, established) = established().await;
    let feeder = feed_forever(&call);
    packets(&uac.rtp[0], 5).await;

    let reply = uac.reinvite(&established, None).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    uac.ack(&reply, 2, None).await;

    // The call stays up and the media stays where it was.
    packets(&uac.rtp[0], 10).await;
    let mut buf = vec![0u8; 2048];
    assert!(uac.rtp[1].try_recv_from(&mut buf).is_err());
    assert!(!call.state().await.map(|s| s.is_final()).unwrap_or(true));
    feeder.abort();
}

/// One 20 ms PCMU RTP packet whose payload is the constant byte `fill`
/// (`0x80` decodes to a large positive sample, `0x00` to a large negative one,
/// so the sign of a decoded frame tells which peer sent it).
fn rtp_packet(ssrc: u32, seq: u16, fill: u8) -> Vec<u8> {
    let mut packet = vec![0x80, 0x00];
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&(u32::from(seq) * 160).to_be_bytes());
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend(std::iter::repeat_n(fill, 160));
    packet
}

/// The RTP address the answerer's SDP names.
fn answer_rtp_addr(sdp: &str) -> std::net::SocketAddr {
    let port = sdp
        .lines()
        .find_map(|l| l.strip_prefix("m=audio "))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|p| p.parse::<u16>().ok())
        .expect("m=audio port");
    format!("127.0.0.1:{port}").parse().unwrap()
}

const OLD_FILL: u8 = 0x80;
const NEW_FILL: u8 = 0x00;

/// A handover: the old peer (`rtp[0]`) is latched, the media is re-pointed to
/// the new peer (`rtp[1]`) through SDP, and the old peer keeps sending for a
/// while after the ACK (it is BYEd only after the new peer is connected),
/// starting before the new peer's first packet. Nothing may latch back to the
/// old peer: outbound audio goes only to the new port and the application
/// only receives the new peer's audio.
async fn trailing_old_peer_rtp_is_ignored(late_offer: bool) {
    let (_server, call, uac, established) = established_with(true).await;
    let rtp_target = answer_rtp_addr(&established.body);
    let (sender, mut receiver) = call.audio().await.expect("audio").split();
    let feeder = tokio::spawn(async move {
        for i in 0u32.. {
            let frame = AudioFrame::new(vec![1000i16; 160], 8_000, 1, i.wrapping_mul(160));
            if sender.send(frame).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    // The old peer talks first, so the engine latches it.
    for seq in 0..5u16 {
        uac.rtp[0]
            .send_to(&rtp_packet(0x1111, seq, OLD_FILL), rtp_target)
            .await
            .unwrap();
    }
    packets(&uac.rtp[0], 5).await;

    let sdp_for_new = uac.sdp(1, 2);
    let reply = if late_offer {
        uac.reinvite(&established, None).await
    } else {
        uac.reinvite(&established, Some(&sdp_for_new)).await
    };
    assert_eq!(reply.status, 200, "{}", reply.body);
    uac.ack(&reply, 2, late_offer.then_some(sdp_for_new.as_str()))
        .await;

    // After the ACK: 15 more old-peer packets (~300 ms); the new peer's
    // first packet comes after the fifth of them.
    let (old, new) = (&uac.rtp[0], &uac.rtp[1]);
    let sending = async {
        for i in 0u16..80 {
            if i < 15 {
                old.send_to(&rtp_packet(0x1111, 5 + i, OLD_FILL), rtp_target)
                    .await
                    .unwrap();
            }
            if i >= 5 {
                new.send_to(&rtp_packet(0x2222, i, NEW_FILL), rtp_target)
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    // The application's view: once the new peer's audio shows up, every
    // later frame is the new peer's.
    let receiving = async {
        tokio::time::timeout(DEADLINE, async {
            let mut new_frames = 0;
            while new_frames < 20 {
                let frame = receiver.recv().await.expect("audio frame");
                let positive = frame.samples.iter().any(|s| *s > 1000);
                let negative = frame.samples.iter().any(|s| *s < -1000);
                if negative {
                    new_frames += 1;
                } else if positive {
                    assert_eq!(new_frames, 0, "old peer audio delivered after the switch");
                }
            }
        })
        .await
        .expect("new peer audio reaches the application");
    };
    tokio::join!(sending, receiving);

    // Outbound audio: only the new port, now that the old peer's trailing
    // packets were all seen.
    drain(&uac.rtp[0]);
    packets(&uac.rtp[1], 10).await;
    let mut buf = vec![0u8; 2048];
    assert!(
        uac.rtp[0].try_recv_from(&mut buf).is_err(),
        "the engine sends audio back to the previous peer"
    );
    feeder.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_offer_reinvite_ignores_trailing_old_peer_rtp() {
    trailing_old_peer_rtp_is_ignored(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offer_reinvite_ignores_trailing_old_peer_rtp() {
    trailing_old_peer_rtp_is_ignored(false).await;
}
