//! One dialog answered with several labelled audio streams (RFC 4574).
//!
//! A loopback UAC offers audio m-lines labelled `caller` and `handler`, both
//! `recvonly`. The UAS answers each on its own RTP port with `sendonly` and
//! feeds every stream its own PCM. Nothing here uses a fixed port: SIP and RTP
//! sockets are bound on port 0.

use std::net::SocketAddr;
use std::time::Duration;

use rvoip_media_core::types::AudioFrame;
use rvoip_sip::api::unified::Config;
use rvoip_sip::{SessionHandle, StreamAnswer, StreamDirection, StreamPeer};
use tokio::net::UdpSocket;

#[path = "support/free_port.rs"]
mod free_port;
use free_port::{probe_udp_port, retry_address_in_use};

const DEADLINE: Duration = Duration::from_secs(10);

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

/// A scripted UAC: one SIP socket plus one RTP socket per offered m-line.
struct Uac {
    sip: UdpSocket,
    rtp: Vec<UdpSocket>,
    server: SocketAddr,
}

struct Answer {
    status: u16,
    body: String,
    to: String,
    contact: String,
}

impl Uac {
    async fn new(server_port: u16, streams: usize) -> Self {
        let sip = UdpSocket::bind("127.0.0.1:0").await.expect("SIP socket");
        let mut rtp = Vec::new();
        for _ in 0..streams {
            rtp.push(UdpSocket::bind("127.0.0.1:0").await.expect("RTP socket"));
        }
        Self {
            sip,
            rtp,
            server: format!("127.0.0.1:{server_port}").parse().unwrap(),
        }
    }

    fn offer(&self, labels: &[Option<&str>]) -> String {
        self.offer_version(labels, 1)
    }

    /// An SDP naming one RTP socket per label, with origin version `version`.
    fn offer_version(&self, labels: &[Option<&str>], version: u32) -> String {
        let mut sdp = format!(
            "v=0\r\no=uac 1 {version} IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n",
        );
        for (socket, label) in self.rtp.iter().zip(labels) {
            sdp.push_str(&format!(
                "m=audio {} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=recvonly\r\n",
                socket.local_addr().unwrap().port()
            ));
            if let Some(label) = label {
                sdp.push_str(&format!("a=label:{label}\r\n"));
            }
        }
        sdp
    }

    async fn invite(&self, labels: &[Option<&str>]) -> Answer {
        let sip_port = self.sip.local_addr().unwrap().port();
        let sdp = self.offer(labels);
        let wire = format!(
            "INVITE sip:obs@{server} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{sip_port};branch=z9hG4bK-multi;rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: <sip:obs@{server}>\r\n\
             Call-ID: multi-stream-test\r\n\
             CSeq: 1 INVITE\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:uac@127.0.0.1:{sip_port}>\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {len}\r\n\r\n{sdp}",
            server = self.server,
            len = sdp.len(),
        );
        self.sip
            .send_to(wire.as_bytes(), self.server)
            .await
            .expect("send INVITE");
        let answer = tokio::time::timeout(DEADLINE, async {
            let mut buf = vec![0u8; 65_535];
            loop {
                let (n, _) = self.sip.recv_from(&mut buf).await.expect("SIP recv");
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let status: u16 = text
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                if status >= 200 {
                    let header = |name: &str| {
                        text.lines()
                            .find(|l| l.to_ascii_lowercase().starts_with(name))
                            .map(|l| l[name.len()..].trim().to_string())
                            .unwrap_or_default()
                    };
                    return Answer {
                        status,
                        to: header("to:"),
                        contact: header("contact:"),
                        body: text.split("\r\n\r\n").nth(1).unwrap_or("").to_string(),
                    };
                }
            }
        })
        .await
        .expect("final response to the INVITE");
        if answer.status == 200 {
            let contact = answer
                .contact
                .trim_matches(|c| c == '<' || c == '>')
                .to_string();
            let ack = format!(
                "ACK {contact} SIP/2.0\r\n\
                 Via: SIP/2.0/UDP 127.0.0.1:{sip_port};branch=z9hG4bK-multi-ack;rport\r\n\
                 From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
                 To: {to}\r\n\
                 Call-ID: multi-stream-test\r\n\
                 CSeq: 1 ACK\r\n\
                 Max-Forwards: 70\r\n\
                 Content-Length: 0\r\n\r\n",
                to = answer.to,
            );
            self.sip
                .send_to(ack.as_bytes(), self.server)
                .await
                .expect("send ACK");
        }
        answer
    }
}

impl Uac {
    /// A UAC request inside the dialog `invite` established.
    fn in_dialog(&self, method: &str, cseq: u32, branch: &str, answer: &Answer) -> String {
        let sip_port = self.sip.local_addr().unwrap().port();
        let contact = answer
            .contact
            .trim_matches(|c| c == '<' || c == '>')
            .to_string();
        format!(
            "{method} {contact} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{sip_port};branch={branch};rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: {to}\r\n\
             Call-ID: multi-stream-test\r\n\
             CSeq: {cseq} {method}\r\n\
             Max-Forwards: 70\r\n\
             Content-Length: 0\r\n\r\n",
            to = answer.to,
        )
    }

    /// End the call from the UAC side and wait for the 200 to the BYE.
    async fn bye(&self, answer: &Answer) {
        let wire = self.in_dialog("BYE", 2, "z9hG4bK-multi-bye", answer);
        self.sip
            .send_to(wire.as_bytes(), self.server)
            .await
            .expect("send BYE");
        tokio::time::timeout(DEADLINE, async {
            let mut buf = vec![0u8; 65_535];
            loop {
                let (n, _) = self.sip.recv_from(&mut buf).await.expect("SIP recv");
                if String::from_utf8_lossy(&buf[..n]).starts_with("SIP/2.0 200") {
                    return;
                }
            }
        })
        .await
        .expect("200 to the BYE");
    }

    /// Wait for the UAS's BYE and answer it with a 200.
    async fn answer_bye(&self) {
        tokio::time::timeout(DEADLINE, async {
            let mut buf = vec![0u8; 65_535];
            loop {
                let (n, from) = self.sip.recv_from(&mut buf).await.expect("SIP recv");
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                if !text.starts_with("BYE ") {
                    continue;
                }
                let echo = |name: &str| {
                    text.lines()
                        .filter(|l| l.to_ascii_lowercase().starts_with(name))
                        .map(|l| format!("{l}\r\n"))
                        .collect::<String>()
                };
                let ok = format!(
                    "SIP/2.0 200 OK\r\n{}{}{}{}{}Content-Length: 0\r\n\r\n",
                    echo("via:"),
                    echo("from:"),
                    echo("to:"),
                    echo("call-id:"),
                    echo("cseq:"),
                );
                self.sip
                    .send_to(ok.as_bytes(), from)
                    .await
                    .expect("send 200");
                return;
            }
        })
        .await
        .expect("BYE from the answerer");
    }
}

impl Uac {
    /// Send re-INVITE `cseq` (with `sdp`, or none for a late offer) inside
    /// the dialog `answer` established; its final response. The response is
    /// ACKed, with `ack_sdp` when it is a 2xx.
    async fn reinvite(
        &self,
        answer: &Answer,
        cseq: u32,
        sdp: Option<&str>,
        ack_sdp: Option<&str>,
    ) -> Answer {
        let sip_port = self.sip.local_addr().unwrap().port();
        let contact = answer
            .contact
            .trim_matches(|c| c == '<' || c == '>')
            .to_string();
        let branch = format!("z9hG4bK-multi-re{cseq}");
        let with_body = |body: Option<&str>| match body {
            Some(sdp) => format!(
                "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                sdp.len()
            ),
            None => "Content-Length: 0\r\n\r\n".to_string(),
        };
        let wire = format!(
            "INVITE {contact} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{sip_port};branch={branch};rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: {to}\r\n\
             Call-ID: multi-stream-test\r\n\
             CSeq: {cseq} INVITE\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:uac@127.0.0.1:{sip_port}>\r\n\
             {body}",
            to = answer.to,
            body = with_body(sdp),
        );
        self.sip
            .send_to(wire.as_bytes(), self.server)
            .await
            .expect("send re-INVITE");
        let reply = tokio::time::timeout(DEADLINE, async {
            let mut buf = vec![0u8; 65_535];
            loop {
                let (n, _) = self.sip.recv_from(&mut buf).await.expect("SIP recv");
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let status: u16 = text
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let header = |name: &str| {
                    text.lines()
                        .find(|l| l.to_ascii_lowercase().starts_with(name))
                        .map(|l| l[name.len()..].trim().to_string())
                        .unwrap_or_default()
                };
                if !text.starts_with("SIP/2.0")
                    || status < 200
                    || !header("cseq:").starts_with(&format!("{cseq} "))
                {
                    continue;
                }
                return Answer {
                    status,
                    to: header("to:"),
                    contact: header("contact:"),
                    body: text.split("\r\n\r\n").nth(1).unwrap_or("").to_string(),
                };
            }
        })
        .await
        .expect("final response to the re-INVITE");
        // A 2xx ACK is a new transaction; a non-2xx ACK reuses the branch.
        let (ack_branch, ack_body) = if reply.status < 300 {
            (format!("{branch}-ack"), ack_sdp)
        } else {
            (branch, None)
        };
        let ack = format!(
            "ACK {contact} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{sip_port};branch={ack_branch};rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: {to}\r\n\
             Call-ID: multi-stream-test\r\n\
             CSeq: {cseq} ACK\r\n\
             Max-Forwards: 70\r\n\
             {body}",
            to = reply.to,
            body = with_body(ack_body),
        );
        self.sip
            .send_to(ack.as_bytes(), self.server)
            .await
            .expect("send ACK");
        reply
    }
}

/// Poll `condition` until it holds or the deadline passes.
async fn eventually<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(DEADLINE, async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for: {what}"));
}

/// `(port, lines of the m-line's section)` for every m-line of an SDP.
fn media_sections(sdp: &str) -> Vec<(u16, Vec<String>)> {
    let mut sections: Vec<(u16, Vec<String>)> = Vec::new();
    for line in sdp.lines() {
        if let Some(rest) = line.strip_prefix("m=") {
            let port = rest.split_whitespace().nth(1).unwrap().parse().unwrap();
            sections.push((port, vec![line.to_string()]));
        } else if let Some((_, lines)) = sections.last_mut() {
            lines.push(line.to_string());
        }
    }
    sections
}

/// The answer with the volatile parts (ports, session id) normalised.
fn normalised(sdp: &str) -> String {
    sdp.lines()
        .map(|line| {
            if line.starts_with("o=") {
                "o=<origin>".to_string()
            } else if let Some(rest) = line.strip_prefix("m=audio ") {
                let (_, tail) = rest.split_once(' ').unwrap();
                format!("m=audio <port> {tail}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Answer every labelled offered stream up to `answered`, `sendonly`.
fn answers_for(streams: &[rvoip_sip::OfferedStream], answered: usize) -> Vec<StreamAnswer> {
    streams
        .iter()
        .take(answered)
        .map(|stream| StreamAnswer {
            index: stream.index,
            label: stream.label.clone().expect("offered streams are labelled"),
            direction: StreamDirection::SendOnly,
        })
        .collect()
}

/// Accept the next INVITE with `answered` streams.
fn serve(
    mut server: StreamPeer,
    answered: usize,
    expected_offered: usize,
) -> tokio::task::JoinHandle<(StreamPeer, SessionHandle)> {
    tokio::spawn(async move {
        let incoming = tokio::time::timeout(DEADLINE, server.wait_for_incoming())
            .await
            .expect("INVITE arrives")
            .expect("incoming call");
        let offered = incoming.offered_streams();
        assert_eq!(offered.len(), expected_offered);
        assert_eq!(offered[0].label.as_deref(), Some("caller"));
        assert_eq!(offered[0].direction, StreamDirection::RecvOnly);
        assert_eq!(offered[0].codecs, vec![0]);
        let call = incoming
            .accept_streams(answers_for(&offered, answered))
            .await
            .expect("accept_streams");
        (server, call)
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answer_two_sendonly_streams() {
    let (server, port) = start_server().await;
    let uac = Uac::new(port, 2).await;
    let answerer = serve(server, 2, 2);
    let answer = uac.invite(&[Some("caller"), Some("handler")]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let _keep = answerer.await.unwrap();

    let sections = media_sections(&answer.body);
    assert_eq!(sections.len(), 2, "{}", answer.body);
    assert_ne!(sections[0].0, 0);
    assert_ne!(sections[1].0, 0);
    assert_ne!(sections[0].0, sections[1].0, "each stream has its own port");
    for ((_, lines), label) in sections.iter().zip(["caller", "handler"]) {
        assert!(lines.contains(&"a=sendonly".to_string()), "{lines:?}");
        assert!(lines.contains(&format!("a=label:{label}")), "{lines:?}");
        assert!(!lines.iter().any(|l| l == "a=recvonly" || l == "a=sendrecv"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reject_extra_stream_with_port_zero() {
    let (server, port) = start_server().await;
    let uac = Uac::new(port, 3).await;
    let answerer = serve(server, 2, 3);
    let answer = uac
        .invite(&[Some("caller"), Some("handler"), Some("extra")])
        .await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let (_server, call) = answerer.await.unwrap();

    let sections = media_sections(&answer.body);
    assert_eq!(sections.len(), 3, "{}", answer.body);
    assert_ne!(sections[0].0, 0);
    assert_ne!(sections[1].0, 0);
    assert_eq!(sections[2].0, 0, "the unanswered stream is port 0");
    assert!(
        call.stream_audio_sender("extra").await.is_err(),
        "a rejected stream has no sender"
    );
    assert!(call.stream_audio_sender("caller").await.is_ok());
}

/// Decode one G.711 mu-law byte to linear PCM.
fn ulaw(byte: u8) -> i16 {
    let byte = !byte;
    let sign = byte & 0x80;
    let exponent = (byte >> 4) & 0x07;
    let mantissa = i32::from(byte & 0x0f);
    let magnitude = (((mantissa << 3) + 0x84) << exponent) - 0x84;
    (if sign != 0 { -magnitude } else { magnitude }) as i16
}

/// Receive `packets` PCMU packets on `socket`; the decoded samples.
async fn receive_pcm(socket: &UdpSocket, packets: usize) -> Vec<i16> {
    let mut samples = Vec::new();
    let mut buf = vec![0u8; 2048];
    tokio::time::timeout(DEADLINE, async {
        for _ in 0..packets {
            let (n, _) = socket.recv_from(&mut buf).await.expect("RTP recv");
            assert!(n > 12, "RTP packet too short");
            assert_eq!(buf[1] & 0x7f, 0, "payload type PCMU");
            samples.extend(buf[12..n].iter().map(|b| ulaw(*b)));
        }
    })
    .await
    .expect("RTP packets arrive on the stream's port");
    samples
}

fn zero_crossings(samples: &[i16]) -> usize {
    samples
        .windows(2)
        .filter(|pair| (pair[0] < 0) != (pair[1] < 0))
        .count()
}

/// Send `frames` 20 ms frames of a `freq` Hz tone.
async fn feed_tone(sender: rvoip_sip::AudioSender, freq: f32, frames: usize) {
    for i in 0..frames {
        let samples = (0..160)
            .map(|j| {
                let t = (i * 160 + j) as f32 / 8_000.0;
                (0.5 * (2.0 * std::f32::consts::PI * freq * t).sin() * 32767.0) as i16
            })
            .collect();
        if sender
            .send(AudioFrame::new(samples, 8_000, 1, (i * 160) as u32))
            .await
            .is_err()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_stream_carries_its_own_audio() {
    let (server, port) = start_server().await;
    let uac = Uac::new(port, 2).await;
    let answerer = serve(server, 2, 2);
    let answer = uac.invite(&[Some("caller"), Some("handler")]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let (_server, call) = answerer.await.unwrap();

    // The answer's ports, matched to the offered m-lines by label.
    let sections = media_sections(&answer.body);
    let port_of = |label: &str| {
        sections
            .iter()
            .find(|(_, lines)| lines.contains(&format!("a=label:{label}")))
            .map(|(port, _)| *port)
            .expect("labelled stream in the answer")
    };
    let (caller_port, handler_port) = (port_of("caller"), port_of("handler"));
    // The UAC listens on its own RTP sockets; the server sends to the
    // addresses the offer named, and the answer's ports are the server's.
    let caller = call.stream_audio_sender("caller").await.expect("caller");
    let handler = call.stream_audio_sender("handler").await.expect("handler");
    let feeders = [
        tokio::spawn(feed_tone(caller, 400.0, 60)),
        tokio::spawn(feed_tone(handler, 800.0, 60)),
    ];
    assert_ne!(caller_port, handler_port);

    let (caller_pcm, handler_pcm) =
        tokio::join!(receive_pcm(&uac.rtp[0], 30), receive_pcm(&uac.rtp[1], 30));
    for feeder in feeders {
        feeder.abort();
    }
    // A tone of f Hz crosses zero 2f times a second: 0.1 per sample at 400 Hz,
    // 0.2 at 800 Hz.
    let density = |pcm: &[i16]| zero_crossings(pcm) as f64 / pcm.len() as f64;
    let (caller_density, handler_density) = (density(&caller_pcm), density(&handler_pcm));
    assert!(
        (0.08..=0.12).contains(&caller_density),
        "caller stream should carry 400 Hz, density {caller_density}"
    );
    assert!(
        (0.16..=0.24).contains(&handler_density),
        "handler stream should carry 800 Hz, density {handler_density}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_stream_unchanged() {
    let (mut server, port) = start_server().await;
    let uac = Uac::new(port, 1).await;
    let answerer = tokio::spawn(async move {
        let incoming = tokio::time::timeout(DEADLINE, server.wait_for_incoming())
            .await
            .expect("INVITE arrives")
            .expect("incoming call");
        let call = incoming.accept().await.expect("accept");
        (server, call)
    });
    let answer = uac.invite(&[None]).await;
    assert_eq!(answer.status, 200);
    let _keep = answerer.await.unwrap();
    // Recorded from the unmodified v0.5.1 tree.
    assert_eq!(
        normalised(&answer.body),
        "v=0\n\
         o=<origin>\n\
         s=Session\n\
         c=IN IP4 127.0.0.1\n\
         t=0 0\n\
         m=audio <port> RTP/AVP 0\n\
         a=rtpmap:0 PCMU/8000\n\
         a=sendonly"
    );
}

/// Which side ends the call.
#[derive(Clone, Copy)]
enum Ender {
    Uac,
    Uas,
}

/// Answer two streams, end the call from `ender`, and prove the extra stream
/// is fully released: its sender stops, the child media session and the
/// `stream_entries` row are gone, and every RTP port is free again.
async fn teardown_releases_extra_streams(ender: Ender) {
    let (server, port) = start_server().await;
    let coordinator = server.coordinator().clone();
    let baseline = coordinator.stream_resource_counts().await;
    assert_eq!(baseline, (0, 0));
    let uac = Uac::new(port, 2).await;
    let answerer = serve(server, 2, 2);
    let answer = uac.invite(&[Some("caller"), Some("handler")]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let (_server, call) = answerer.await.unwrap();
    let ports: Vec<u16> = media_sections(&answer.body)
        .iter()
        .map(|(port, _)| *port)
        .collect();
    assert_eq!(
        coordinator.stream_resource_counts().await,
        (1, 2),
        "one multi-stream dialog: the primary plus one child session"
    );
    let handler = call.stream_audio_sender("handler").await.expect("handler");

    match ender {
        Ender::Uac => {
            uac.bye(&answer).await;
            tokio::time::timeout(DEADLINE, call.wait_for_end(Some(DEADLINE)))
                .await
                .expect("UAS call ends")
                .expect("UAS sees the BYE");
        }
        Ender::Uas => {
            let bye = tokio::spawn({
                let call = call.clone();
                async move { call.hangup().await }
            });
            uac.answer_bye().await;
            let _ = tokio::time::timeout(DEADLINE, bye).await;
        }
    }

    // The stream sender stops once the call is gone.
    let frame = || AudioFrame::new(vec![0i16; 160], 8_000, 1, 0);
    eventually("the extra stream's sender to fail", || {
        let handler = handler.clone();
        async move { handler.send(frame()).await.is_err() }
    })
    .await;
    // Child sessions and the stream row are released back to the baseline.
    eventually("stream resources back to baseline", || {
        let coordinator = coordinator.clone();
        async move { coordinator.stream_resource_counts().await == baseline }
    })
    .await;
    // Every RTP port the answer named is free again.
    for port in ports {
        eventually("the answered RTP port to be released", || async move {
            UdpSocket::bind(("127.0.0.1", port)).await.is_ok()
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bye_from_caller_releases_extra_streams() {
    teardown_releases_extra_streams(Ender::Uac).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bye_from_answerer_releases_extra_streams() {
    teardown_releases_extra_streams(Ender::Uas).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offer_with_odd_label_value_still_parses() {
    let (server, port) = start_server().await;
    let uac = Uac::new(port, 1).await;
    let answerer = tokio::spawn({
        let mut server = server;
        async move {
            let incoming = tokio::time::timeout(DEADLINE, server.wait_for_incoming())
                .await
                .expect("INVITE arrives")
                .expect("incoming call");
            let label = incoming.offered_streams()[0].label.clone();
            let call = incoming.accept().await.expect("accept");
            (server, call, label)
        }
    });
    // An RFC 4574-invalid label (embedded space, non-ASCII) must not make the
    // offer unparseable: inbound parsing stays lenient as before.
    let answer = uac.invite(&[Some("odd label \u{e9}")]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let (_server, _call, label) = answerer.await.unwrap();
    assert_eq!(label.as_deref(), Some("odd label \u{e9}"));
}

/// One m-line of an SDP: `(port, a=label, direction attribute)`.
type Stream = (u16, Option<String>, Option<String>);

/// `(origin version, streams)` of a multi-stream SDP.
fn streams_of(sdp: &str) -> (u64, Vec<Stream>) {
    let version = sdp
        .lines()
        .find_map(|l| l.strip_prefix("o="))
        .and_then(|o| o.split_whitespace().nth(2))
        .and_then(|v| v.parse().ok())
        .expect("o= version");
    let streams = media_sections(sdp)
        .into_iter()
        .map(|(port, lines)| {
            let label = lines
                .iter()
                .find_map(|l| l.strip_prefix("a=label:"))
                .map(str::to_string);
            let direction = lines
                .iter()
                .map(|l| l.trim_start_matches("a="))
                .find(|l| ["sendonly", "recvonly", "sendrecv", "inactive"].contains(l))
                .map(str::to_string);
            (port, label, direction)
        })
        .collect();
    (version, streams)
}

/// A two-stream (`caller`, `handler`) dialog: the UAC, the 200 and the call.
async fn two_stream_call() -> (Uac, Answer, StreamPeer, SessionHandle) {
    let (server, port) = start_server().await;
    let uac = Uac::new(port, 2).await;
    let answerer = serve(server, 2, 2);
    let answer = uac.invite(&[Some("caller"), Some("handler")]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let (server, call) = answerer.await.unwrap();
    (uac, answer, server, call)
}

/// The re-INVITE's SDP keeps both streams: two m-lines, the handler stream
/// on its original port, label and direction, the caller stream labelled,
/// and a higher origin version (RFC 3264 6 and 8).
fn assert_keeps_both_streams(initial: &Answer, reinvite: &Answer) {
    let (initial_version, initial_streams) = streams_of(&initial.body);
    let (version, streams) = streams_of(&reinvite.body);
    assert_eq!(streams.len(), 2, "{}", reinvite.body);
    assert!(version > initial_version, "{}", reinvite.body);
    assert_eq!(streams[0].1.as_deref(), Some("caller"), "{}", reinvite.body);
    assert_ne!(streams[0].0, 0);
    assert_eq!(streams[1], initial_streams[1], "{}", reinvite.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_offer_reinvite_reoffers_every_stream() {
    let (uac, answer, _server, call) = two_stream_call().await;
    let ack_answer = uac.offer_version(&[Some("caller"), Some("handler")], 2);
    let reply = uac.reinvite(&answer, 2, None, Some(&ack_answer)).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_keeps_both_streams(&answer, &reply);

    // The extra stream still carries its audio after the renegotiation.
    let handler = call.stream_audio_sender("handler").await.expect("handler");
    let feeder = tokio::spawn(feed_tone(handler, 800.0, 40));
    receive_pcm(&uac.rtp[1], 10).await;
    feeder.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offer_reinvite_is_answered_on_every_stream() {
    let (uac, answer, _server, _call) = two_stream_call().await;
    let offer = uac.offer_version(&[Some("caller"), Some("handler")], 2);
    let reply = uac.reinvite(&answer, 2, Some(&offer), None).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_keeps_both_streams(&answer, &reply);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reoffer_dropping_a_stream_is_refused() {
    let (uac, answer, _server, call) = two_stream_call().await;
    // A one-m-line re-offer removes the handler stream (RFC 3264 8).
    let offer = uac.offer_version(&[Some("caller")], 2);
    let reply = uac.reinvite(&answer, 2, Some(&offer), None).await;
    assert_eq!(reply.status, 488, "{}", reply.body);
    assert!(call.stream_audio_sender("handler").await.is_ok());
}
