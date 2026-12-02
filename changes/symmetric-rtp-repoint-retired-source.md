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
from Y keeps being heard. At most four retired sources are kept (oldest
dropped), so a chain of quick re-points also refuses the first peer; the first
drop of a retired source in a generation is logged at debug level.

This entry's file name needs the pull request number prefix
(`<pr>-symmetric-rtp-repoint-retired-source.md`) before the PR Gate accepts it.
