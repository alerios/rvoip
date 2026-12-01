Symmetric-RTP learning no longer falls back to the previous peer after the
remote RTP address changes through SDP (offer- or answer-bearing re-INVITE,
late-offer ACK answer, UPDATE). `UdpRtpTransport::set_remote_rtp_addr` now
remembers the source the call was talking to (the signalled or latched address
before the change) and the receive loop's learner refuses it for the new
generation: trailing packets from the previous peer, which a handover leaves
running until the old leg is BYEd, no longer latch as the first source and send
the call's media back to it. They are dropped and counted in
`SymmetricRtpDiagnostics::rejected_packets`. Latching a new source (NAT
traversal), probation and the rebinding limits are unchanged, as are calls
whose remote address never changes. Only the immediately previous source is
remembered.

This entry's file name needs the pull request number prefix
(`<pr>-symmetric-rtp-repoint-retired-source.md`) before the PR Gate accepts it.
