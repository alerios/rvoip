//! A late-offer re-INVITE whose ACK never arrives (RFC 3261 §13.3.1.4).
//!
//! The answerer sends its SDP offer in the 200 to a body-less re-INVITE and
//! waits for the answer in the ACK. When no ACK arrives within 64*T1 (the
//! transaction timeout), the pending offer is abandoned: the previous media
//! stays and later re-INVITEs are accepted instead of answered 491 forever.
//!
//! The transaction timeout is shortened for this binary through the
//! `RVOIP_TEST_TRANSACTION_TIMEOUT_MS` test hook, set before any peer starts.
//! Nothing here uses a fixed port: SIP and RTP sockets are bound on port 0.

use std::sync::Once;
use std::time::Duration;

use rvoip_sip::api::unified::Config;
use rvoip_sip::{SessionHandle, StreamPeer};
use tokio::net::UdpSocket;

#[path = "support/free_port.rs"]
mod free_port;
use free_port::{probe_udp_port, retry_address_in_use};

const DEADLINE: Duration = Duration::from_secs(10);
const CALL_ID: &str = "reinvite-ack-timeout-test";
/// The shortened transaction timeout (64*T1) for every peer in this binary.
const TRANSACTION_TIMEOUT_MS: &str = "1500";

static SHORT_TIMERS: Once = Once::new();

async fn start_server() -> (StreamPeer, u16) {
    SHORT_TIMERS.call_once(|| {
        std::env::set_var("RVOIP_TEST_TRANSACTION_TIMEOUT_MS", TRANSACTION_TIMEOUT_MS);
    });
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

#[derive(Debug)]
struct Reply {
    status: u16,
    body: String,
    to: String,
    contact: String,
}

struct Uac {
    sip: UdpSocket,
    rtp: [UdpSocket; 2],
    server: std::net::SocketAddr,
}

impl Uac {
    async fn new(server_port: u16) -> Self {
        let bind = || async { UdpSocket::bind("127.0.0.1:0").await.expect("socket") };
        Self {
            sip: bind().await,
            rtp: [bind().await, bind().await],
            server: format!("127.0.0.1:{server_port}").parse().unwrap(),
        }
    }

    fn port(&self) -> u16 {
        self.sip.local_addr().unwrap().port()
    }

    fn sdp(&self, index: usize, version: u32) -> String {
        format!(
            "v=0\r\no=uac 1 {version} IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             m=audio {} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=recvonly\r\n",
            self.rtp[index].local_addr().unwrap().port()
        )
    }

    async fn send(&self, wire: String) {
        self.sip
            .send_to(wire.as_bytes(), self.server)
            .await
            .expect("send SIP");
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
                if !header("cseq:").starts_with(&format!("{cseq} ")) {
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

    /// The ACK for a final response to INVITE `cseq`. A 2xx ACK is its own
    /// transaction; a non-2xx ACK reuses the INVITE's branch.
    async fn ack(&self, target: &str, reply: &Reply, cseq: u32, branch: &str) {
        self.send(format!(
            "ACK {target} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{port};branch={branch};rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: {to}\r\n\
             Call-ID: {CALL_ID}\r\n\
             CSeq: {cseq} ACK\r\n\
             Max-Forwards: 70\r\n\
             Content-Length: 0\r\n\r\n",
            port = self.port(),
            to = reply.to,
        ))
        .await;
    }

    async fn invite(&self) -> Reply {
        let sdp = self.sdp(0, 1);
        self.send(format!(
            "INVITE sip:obs@{server} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{port};branch=z9hG4bK-ackto-1;rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: <sip:obs@{server}>\r\n\
             Call-ID: {CALL_ID}\r\n\
             CSeq: 1 INVITE\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:uac@127.0.0.1:{port}>\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {len}\r\n\r\n{sdp}",
            server = self.server,
            port = self.port(),
            len = sdp.len(),
        ))
        .await;
        let reply = self.read_reply(1).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        let target = reply.contact.trim_matches(|c| c == '<' || c == '>');
        self.ack(target, &reply, 1, "z9hG4bK-ackto-1-ack").await;
        reply
    }

    /// Send re-INVITE `cseq` with `sdp` (or none); its final response. A
    /// non-2xx is ACKed here; a 2xx is left to the caller.
    async fn reinvite(&self, established: &Reply, cseq: u32, sdp: Option<&str>) -> Reply {
        let target = established.contact.trim_matches(|c| c == '<' || c == '>');
        let branch = format!("z9hG4bK-ackto-{cseq}");
        let (content, body) = match sdp {
            Some(sdp) => ("Content-Type: application/sdp\r\n", sdp),
            None => ("", ""),
        };
        self.send(format!(
            "INVITE {target} SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{port};branch={branch};rport\r\n\
             From: <sip:uac@127.0.0.1>;tag=uactag\r\n\
             To: {to}\r\n\
             Call-ID: {CALL_ID}\r\n\
             CSeq: {cseq} INVITE\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:uac@127.0.0.1:{port}>\r\n\
             {content}Content-Length: {len}\r\n\r\n{body}",
            port = self.port(),
            to = established.to,
            len = body.len(),
        ))
        .await;
        let reply = self.read_reply(cseq).await;
        if reply.status >= 300 {
            self.ack(target, &reply, cseq, &branch).await;
        }
        reply
    }
}

async fn established() -> (StreamPeer, SessionHandle, Uac, Reply) {
    let (mut server, port) = start_server().await;
    let uac = Uac::new(port).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unacked_late_offer_reinvite_is_abandoned_and_later_reinvites_succeed() {
    let (_server, call, uac, established) = established().await;

    // A late-offer re-INVITE: the 200 carries our offer. Never ACKed.
    let late = uac.reinvite(&established, 2, None).await;
    assert_eq!(late.status, 200, "{}", late.body);
    assert!(late.body.contains("m=audio"), "200 carries an offer");

    // While the answer is awaited, another offer is glare (RFC 6337).
    let glare = uac.reinvite(&established, 3, Some(&uac.sdp(1, 2))).await;
    assert_eq!(glare.status, 491, "{}", glare.body);

    // After the transaction timeout the pending offer is abandoned, so a
    // later offer is accepted. Retried until then (each retry is answered
    // 491 at once while the offer is still pending).
    let mut cseq = 4;
    let accepted = tokio::time::timeout(DEADLINE, async {
        loop {
            let reply = uac.reinvite(&established, cseq, Some(&uac.sdp(1, 3))).await;
            if reply.status != 491 {
                return reply;
            }
            cseq += 1;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("a re-INVITE after the ACK timeout is not refused forever");
    assert_eq!(accepted.status, 200, "{}", accepted.body);
    let target = established.contact.trim_matches(|c| c == '<' || c == '>');
    uac.ack(
        target,
        &accepted,
        cseq,
        &format!("z9hG4bK-ackto-{cseq}-ack"),
    )
    .await;

    // The call survived: no BYE, still established.
    assert!(!call.state().await.map(|s| s.is_final()).unwrap_or(true));
}
