---
section: Fixed
breaking: false
---
Symmetric-RTP learning no longer falls back to the previous peer after the
remote RTP address changes through SDP (offer- or answer-bearing re-INVITE,
late-offer ACK answer, UPDATE). `UdpRtpTransport::set_remote_rtp_addr` now
tracks the last signalled address and, when a different one is signalled,
retires the sources the old peer sends from (the latched source and the
previous signalled address); the receive loop's learner refuses them for the
new generation: trailing packets from the previous peer, which a handover leaves
running until the old leg is BYEd, no longer latch as the first source and send
the call's media back to it. They are dropped and counted in
`SymmetricRtpDiagnostics::rejected_packets`. Latching a new source (NAT
traversal), probation and the rebinding limits are unchanged, as are calls
whose remote address never changes. Signalling the same address again (hold,
resume, codec change) retires nothing, so a NAT'd peer that signals X but sends
from Y keeps being heard. A source stays retired for `RETIRED_SOURCE_TTL`
(5 s, exported from `rvoip_rtp_core::transport`) after the re-point that
retired it, long enough for the old leg's trailing packets; after that it is an
ordinary new source again, so a NAT'd peer re-pointed away and back (music on
hold, a direct-media B2BUA) is heard and re-latched once the window passes. At
most four distinct retired sources are kept (oldest dropped), so a chain of
quick re-points also refuses the first peer; the first drop of a retired source
in a generation is logged at debug level.

A remote RTP address that names no destination, an unspecified IP (`0.0.0.0`,
the RFC 2543 hold form, or `::`) or port 0, is no longer stored as the
destination: `set_remote_rtp_addr` keeps the current destination and latch and
retires nothing, so a NAT'd peer is still heard when such a hold ends.
Previously the transport sent to `0.0.0.0`, which Linux delivers to the local
host.

This entry's file name needs the pull request number prefix
(`<pr>-symmetric-rtp-repoint-retired-source.md`) before the PR Gate accepts it.
