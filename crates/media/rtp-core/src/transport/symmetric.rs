//! Symmetric-RTP destination learning with bounded rebinding.
//!
//! A peer behind NAT may send RTP from a different socket than the address in
//! SDP.  The first valid RTP packet therefore latches the observed source.
//! Moving an established latch is deliberately stricter: the source must pass
//! a short same-SSRC/sequence probation and the number of moves is bounded.
//! This does not replace SRTP authentication, but it prevents a single spoofed
//! UDP packet from redirecting an established plain-RTP call.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use tracing::debug;

/// Most sources remembered as retired by SDP re-points. A handover leaves the
/// previous peer's trailing packets for a short while, so a chain of quick
/// re-points (A to B to C) must still refuse A; four distinct sources cover
/// that. When the set is full the oldest entry is dropped.
pub(crate) const MAX_RETIRED_SOURCES: usize = 4;

/// How long a source stays retired, measured from the re-point that retired
/// it. The retirement only has to outlive the previous peer's trailing
/// packets: a handover BYEs the old leg once the new one is connected, which
/// takes well under a second; five seconds leaves margin for a slow BYE.
/// After it the source is an ordinary new source again, so a NAT'd peer that
/// comes back (A to B to A, music on hold, a direct-media B2BUA) is heard
/// and re-latched instead of being refused for the rest of the call.
pub const RETIRED_SOURCE_TTL: Duration = Duration::from_secs(5);

/// One source retired by an SDP re-point, refused until `until`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RetiredSource {
    pub(crate) address: SocketAddr,
    pub(crate) until: Instant,
}

/// The retired sources shared between the control plane (writer) and the
/// receive loop (reads it when it sees a new generation), oldest first, each
/// address at most once.
pub(crate) type RetiredSources = ArcSwap<Vec<RetiredSource>>;

/// `set` with `retired` added (as the newest, retired until `now` +
/// [`RETIRED_SOURCE_TTL`], dropping the oldest beyond
/// [`MAX_RETIRED_SOURCES`]), `unretired` and the entries expired at `now`
/// removed: the address a re-point now names is the live peer again and must
/// be learnable. Each address is kept once (the previous signalled and the
/// latched address are the same for a peer that is not NAT'd).
pub(crate) fn retire_sources(
    set: &RetiredSources,
    retired: &[SocketAddr],
    unretired: SocketAddr,
    now: Instant,
) {
    let until = now + RETIRED_SOURCE_TTL;
    set.rcu(|current| {
        let mut next: Vec<RetiredSource> = current
            .iter()
            .copied()
            .filter(|r| r.address != unretired && r.until > now && !retired.contains(&r.address))
            .collect();
        for address in retired.iter().copied() {
            if address != unretired && !next.iter().any(|r| r.address == address) {
                next.push(RetiredSource { address, until });
            }
        }
        let excess = next.len().saturating_sub(MAX_RETIRED_SOURCES);
        next.drain(..excess);
        next
    });
}

/// Policy for learning and rebinding a symmetric-RTP destination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SymmetricRtpPolicy {
    /// Whether validated inbound RTP may update the outbound destination.
    pub enabled: bool,
    /// Permit a rebind to a different IP address. The default only permits a
    /// source-port change on the already-latched IP.
    pub allow_ip_change: bool,
    /// Consecutive packets required from a new source before it becomes the
    /// outbound destination.
    pub probation_packets: u8,
    /// Maximum accepted destination changes after the initial latch.
    pub max_rebindings: u8,
    /// Maximum time allowed to complete one probation sequence.
    pub rebind_window: Duration,
    /// Largest forward RTP sequence-number jump accepted during probation.
    pub max_sequence_jump: u16,
}

impl Default for SymmetricRtpPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_ip_change: false,
            probation_packets: 3,
            max_rebindings: 2,
            rebind_window: Duration::from_secs(2),
            max_sequence_jump: 512,
        }
    }
}

impl SymmetricRtpPolicy {
    /// A policy that never learns a destination from inbound RTP.
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            allow_ip_change: false,
            probation_packets: 1,
            max_rebindings: 0,
            rebind_window: Duration::from_secs(1),
            max_sequence_jump: 1,
        }
    }

    /// Validate bounds before a receive task is started.
    pub fn validate(self) -> Result<(), &'static str> {
        if self.probation_packets == 0 || self.probation_packets > 32 {
            return Err("symmetric RTP probation_packets must be between 1 and 32");
        }
        if self.rebind_window.is_zero() || self.rebind_window > Duration::from_secs(60) {
            return Err("symmetric RTP rebind_window must be greater than zero and at most 60s");
        }
        if self.max_sequence_jump == 0 || self.max_sequence_jump >= 0x8000 {
            return Err("symmetric RTP max_sequence_jump must be between 1 and 32767");
        }
        Ok(())
    }

    /// Permit authenticated deployments to opt into bounded IP changes.
    pub const fn with_ip_change(mut self, enabled: bool) -> Self {
        self.allow_ip_change = enabled;
        self
    }
}

/// Aggregate-only diagnostics. No peer address, SSRC, token, or session ID is
/// exposed, so this snapshot is safe to include in operational diagnostics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SymmetricRtpDiagnostics {
    pub destination_learned: bool,
    pub accepted_rebindings: u64,
    pub probation_packets: u64,
    pub rejected_packets: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SymmetricRtpDecision {
    Accept,
    LatchInitial,
    Probation,
    Rebind,
    Reject,
}

#[derive(Clone, Copy, Debug)]
struct LatchedSource {
    address: SocketAddr,
    ssrc: u32,
    last_sequence: u16,
}

#[derive(Clone, Copy, Debug)]
struct RebindCandidate {
    address: SocketAddr,
    ssrc: u32,
    last_sequence: u16,
    packets: u8,
    started_at: Instant,
}

pub(crate) struct SymmetricRtpLearner {
    policy: SymmetricRtpPolicy,
    latched: Option<LatchedSource>,
    candidate: Option<RebindCandidate>,
    rebindings: u8,
    /// The sources signalled destination changes moved away from (see
    /// [`Self::reset_after_repoint`]), at most [`MAX_RETIRED_SOURCES`].
    /// Packets from them are refused until their retirement expires.
    retired: Vec<RetiredSource>,
    /// Whether this generation already logged a retired-source drop.
    retired_drop_logged: bool,
}

impl SymmetricRtpLearner {
    pub(crate) fn new(policy: SymmetricRtpPolicy) -> Self {
        Self {
            policy,
            latched: None,
            candidate: None,
            rebindings: 0,
            retired: Vec::new(),
            retired_drop_logged: false,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.latched = None;
        self.candidate = None;
        self.rebindings = 0;
        self.retired.clear();
        self.retired_drop_logged = false;
    }

    /// Restart learning after signalling moved the remote destination, and
    /// remember `retired`, the sources it moved away from (at most
    /// [`MAX_RETIRED_SOURCES`], the newest kept). The previous peer
    /// commonly keeps sending for a short while (a handover BYEs it only
    /// after the new peer is connected); its packets must not become the
    /// first latched source of the new generation, which would send the
    /// call's media back to it. Each retirement ends at its `until`
    /// ([`RETIRED_SOURCE_TTL`] after the re-point); sources other than
    /// `retired`, and retired ones after that, are learned as before.
    pub(crate) fn reset_after_repoint(&mut self, retired: &[RetiredSource]) {
        self.reset();
        let excess = retired.len().saturating_sub(MAX_RETIRED_SOURCES);
        self.retired.extend_from_slice(&retired[excess..]);
    }

    pub(crate) fn observe(
        &mut self,
        source: SocketAddr,
        ssrc: u32,
        sequence: u16,
        now: Instant,
    ) -> SymmetricRtpDecision {
        if !self.policy.enabled {
            return SymmetricRtpDecision::Accept;
        }

        if self
            .retired
            .iter()
            .any(|r| r.address == source && now < r.until)
        {
            if !self.retired_drop_logged {
                self.retired_drop_logged = true;
                debug!("dropping RTP from a source retired by an SDP re-point");
            }
            return SymmetricRtpDecision::Reject;
        }

        let Some(mut latched) = self.latched else {
            self.latched = Some(LatchedSource {
                address: source,
                ssrc,
                last_sequence: sequence,
            });
            return SymmetricRtpDecision::LatchInitial;
        };

        if source == latched.address {
            // A packet from the established source wins over an in-progress
            // candidate. Legitimate SSRC changes are learned only on that
            // established tuple.
            latched.ssrc = ssrc;
            latched.last_sequence = sequence;
            self.latched = Some(latched);
            self.candidate = None;
            return SymmetricRtpDecision::Accept;
        }

        if self.rebindings >= self.policy.max_rebindings
            || (!self.policy.allow_ip_change && source.ip() != latched.address.ip())
            || ssrc != latched.ssrc
        {
            self.candidate = None;
            return SymmetricRtpDecision::Reject;
        }

        let candidate = match self.candidate {
            Some(candidate)
                if candidate.address == source
                    && candidate.ssrc == ssrc
                    && now.duration_since(candidate.started_at) <= self.policy.rebind_window =>
            {
                candidate
            }
            _ => {
                let delta = sequence.wrapping_sub(latched.last_sequence);
                if delta == 0 || delta > self.policy.max_sequence_jump {
                    self.candidate = None;
                    return SymmetricRtpDecision::Reject;
                }
                let candidate = RebindCandidate {
                    address: source,
                    ssrc,
                    last_sequence: sequence,
                    packets: 1,
                    started_at: now,
                };
                if self.policy.probation_packets == 1 {
                    self.accept_candidate(candidate);
                    return SymmetricRtpDecision::Rebind;
                }
                self.candidate = Some(candidate);
                return SymmetricRtpDecision::Probation;
            }
        };

        let delta = sequence.wrapping_sub(candidate.last_sequence);
        if delta == 0 || delta > self.policy.max_sequence_jump {
            self.candidate = None;
            return SymmetricRtpDecision::Reject;
        }

        let candidate = RebindCandidate {
            last_sequence: sequence,
            packets: candidate.packets.saturating_add(1),
            ..candidate
        };
        if candidate.packets >= self.policy.probation_packets {
            self.accept_candidate(candidate);
            SymmetricRtpDecision::Rebind
        } else {
            self.candidate = Some(candidate);
            SymmetricRtpDecision::Probation
        }
    }

    fn accept_candidate(&mut self, candidate: RebindCandidate) {
        self.latched = Some(LatchedSource {
            address: candidate.address,
            ssrc: candidate.ssrc,
            last_sequence: candidate.last_sequence,
        });
        self.candidate = None;
        self.rebindings = self.rebindings.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(ip: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::from((ip, port))
    }

    #[test]
    fn rebind_requires_probation_and_preserves_same_ip_by_default() {
        let now = Instant::now();
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        let original = addr([192, 0, 2, 10], 20_000);
        let rebound = addr([192, 0, 2, 10], 30_000);

        assert_eq!(
            learner.observe(original, 7, 100, now),
            SymmetricRtpDecision::LatchInitial
        );
        assert_eq!(
            learner.observe(rebound, 7, 101, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(rebound, 7, 102, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(rebound, 7, 103, now),
            SymmetricRtpDecision::Rebind
        );
        assert_eq!(
            learner.observe(rebound, 7, 104, now),
            SymmetricRtpDecision::Accept
        );
    }

    #[test]
    fn different_ip_ssrc_and_large_jump_are_rejected() {
        let now = Instant::now();
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        let original = addr([192, 0, 2, 10], 20_000);
        assert_eq!(
            learner.observe(original, 7, 100, now),
            SymmetricRtpDecision::LatchInitial
        );
        assert_eq!(
            learner.observe(addr([198, 51, 100, 1], 20_001), 7, 101, now),
            SymmetricRtpDecision::Reject
        );
        assert_eq!(
            learner.observe(addr([192, 0, 2, 10], 20_001), 8, 101, now),
            SymmetricRtpDecision::Reject
        );
        assert_eq!(
            learner.observe(addr([192, 0, 2, 10], 20_001), 7, 10_000, now),
            SymmetricRtpDecision::Reject
        );
    }

    #[test]
    fn established_source_cancels_spoof_candidate() {
        let now = Instant::now();
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        let original = addr([192, 0, 2, 10], 20_000);
        let candidate = addr([192, 0, 2, 10], 20_001);
        learner.observe(original, 7, 100, now);
        assert_eq!(
            learner.observe(candidate, 7, 101, now),
            SymmetricRtpDecision::Probation
        );
        assert_eq!(
            learner.observe(original, 7, 101, now),
            SymmetricRtpDecision::Accept
        );
        assert_eq!(
            learner.observe(candidate, 7, 102, now),
            SymmetricRtpDecision::Probation
        );
    }

    fn retired(address: SocketAddr, until: Instant) -> RetiredSource {
        RetiredSource { address, until }
    }

    #[test]
    fn retired_source_is_never_latched_but_new_sources_are() {
        let now = Instant::now();
        let until = now + RETIRED_SOURCE_TTL;
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        let old = addr([192, 0, 2, 10], 20_000);
        let new = addr([192, 0, 2, 11], 30_000);
        learner.observe(old, 7, 100, now);
        learner.reset_after_repoint(&[retired(old, until)]);
        // Trailing packets from the previous peer do not latch, however many.
        for sequence in 101..110 {
            assert_eq!(
                learner.observe(old, 7, sequence, now),
                SymmetricRtpDecision::Reject
            );
        }
        // A new source still latches initially.
        assert_eq!(
            learner.observe(new, 9, 1, now),
            SymmetricRtpDecision::LatchInitial
        );
        // And the previous peer stays rejected after that.
        assert_eq!(
            learner.observe(old, 7, 111, now),
            SymmetricRtpDecision::Reject
        );
        // A plain reset forgets the retired source.
        learner.reset();
        assert_eq!(
            learner.observe(old, 7, 112, now),
            SymmetricRtpDecision::LatchInitial
        );
    }

    #[test]
    fn a_retired_source_is_learnable_again_once_its_ttl_passed() {
        let now = Instant::now();
        let until = now + RETIRED_SOURCE_TTL;
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        let old = addr([192, 0, 2, 10], 20_000);
        learner.reset_after_repoint(&[retired(old, until)]);
        assert_eq!(
            learner.observe(old, 7, 1, until - Duration::from_millis(1)),
            SymmetricRtpDecision::Reject,
            "a trailing packet within the TTL is refused"
        );
        assert_eq!(
            learner.observe(old, 7, 2, until),
            SymmetricRtpDecision::LatchInitial,
            "after the TTL the source is an ordinary new source"
        );
    }

    #[test]
    fn a_chain_of_repoints_still_refuses_the_first_peer() {
        let now = Instant::now();
        let until = now + RETIRED_SOURCE_TTL;
        let mut learner = SymmetricRtpLearner::new(SymmetricRtpPolicy::default());
        let (a, b) = (addr([192, 0, 2, 10], 20_000), addr([192, 0, 2, 11], 20_000));
        let c = addr([192, 0, 2, 12], 20_000);
        // A to B to C: both earlier peers are retired.
        learner.reset_after_repoint(&[retired(a, until), retired(b, until)]);
        assert_eq!(learner.observe(a, 1, 1, now), SymmetricRtpDecision::Reject);
        assert_eq!(learner.observe(b, 2, 1, now), SymmetricRtpDecision::Reject);
        assert_eq!(
            learner.observe(c, 3, 1, now),
            SymmetricRtpDecision::LatchInitial
        );
    }

    fn addresses(set: &RetiredSources) -> Vec<SocketAddr> {
        set.load().iter().map(|r| r.address).collect()
    }

    #[test]
    fn retired_set_is_bounded_oldest_dropped_and_unretire_works() {
        let now = Instant::now();
        let set = RetiredSources::from_pointee(Vec::new());
        let ports: Vec<SocketAddr> = (0..6).map(|i| addr([192, 0, 2, 1], 1000 + i)).collect();
        for p in &ports {
            retire_sources(&set, &[*p], addr([192, 0, 2, 99], 1), now);
        }
        assert_eq!(addresses(&set), ports[2..].to_vec());
        // Re-pointing back to a retired address makes it learnable again.
        retire_sources(&set, &[], ports[3], now);
        assert!(!addresses(&set).contains(&ports[3]));
        assert_eq!(set.load().len(), MAX_RETIRED_SOURCES - 1);
    }

    #[test]
    fn retired_set_holds_each_source_once() {
        let now = Instant::now();
        let set = RetiredSources::from_pointee(Vec::new());
        let live = addr([192, 0, 2, 99], 1);
        let (a, b, c, d) = (
            addr([192, 0, 2, 1], 1),
            addr([192, 0, 2, 2], 1),
            addr([192, 0, 2, 3], 1),
            addr([192, 0, 2, 4], 1),
        );
        // A non-NAT'd peer: previous signalled == latched, retired twice.
        for p in [a, b, c, d] {
            retire_sources(&set, &[p, p], live, now);
        }
        assert_eq!(addresses(&set), vec![a, b, c, d], "four distinct hops kept");
    }

    #[test]
    fn retire_stamps_the_ttl_from_the_repoint_and_prunes_expired_entries() {
        let then = Instant::now();
        let set = RetiredSources::from_pointee(Vec::new());
        let live = addr([192, 0, 2, 99], 1);
        let (a, b) = (addr([192, 0, 2, 1], 1), addr([192, 0, 2, 2], 1));
        retire_sources(&set, &[a], live, then);
        assert_eq!(set.load()[0].until, then + RETIRED_SOURCE_TTL);
        let later = then + RETIRED_SOURCE_TTL;
        retire_sources(&set, &[b], live, later);
        assert_eq!(addresses(&set), vec![b], "the expired entry is gone");
        // Retiring an address again restamps it.
        retire_sources(&set, &[b], live, later + Duration::from_secs(1));
        assert_eq!(
            set.load()[0].until,
            later + Duration::from_secs(1) + RETIRED_SOURCE_TTL
        );
    }
}
