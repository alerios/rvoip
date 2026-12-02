---
section: Added
breaking: true
---
An inbound re-INVITE on an established dialog is now surfaced to the
application as `Event::ReinviteReceived { call_id, headers, sdp, request }`
(`headers`: lower-cased name to first value; `sdp`: `None` for a late-offer
re-INVITE; `request`: the typed `IncomingRequest`), alongside the existing
`UpdateReceived`. `CallbackPeer` handlers get a matching
`on_reinvite_received(request, sdp)` hook. The event is a notification: the
re-INVITE is still answered automatically.

A late-offer re-INVITE (no SDP, RFC 3261 §14.2) in `Active` (not yet in `OnHold`) is now answered
with a fresh offer for the current local media (same session, `o=` version
incremented) instead of the stale previous SDP, and the SDP answer in the ACK is
applied: the negotiated remote media is updated and the RTP session is
re-pointed to the new address, port and codec. An ACK without SDP, or with an
unusable answer, keeps the previous media and logs a warning rather than ending
the call. When no ACK arrives at all within the transaction timeout (64*T1,
32 s by default), the offer is abandoned the same way (previous media kept, a
warning logged, the call not ended), so later re-INVITEs and session refreshes
are no longer answered 491. Offer-bearing re-INVITEs already re-pointed the RTP session and are
unchanged, as are calls that never see a re-INVITE. On a dialog answered with
`accept_streams`, the re-offer (late offer) or answer (offer-bearing re-INVITE)
keeps every m-line (RFC 3264 §6 and §8): the primary stream is renegotiated and
keeps its `a=label`, the extra streams keep their port, label and direction (and
their original remote address). A re-offer that removes an m-line or disables an
answered extra stream is answered 488 and the media is kept.

The 2xx to a re-INVITE now carries the dialog's Contact header (RFC 3261
§13.3.1.4), as the 2xx to the initial INVITE already did.

Breaking: `Event` is not `#[non_exhaustive]`, so the new
`Event::ReinviteReceived` variant breaks an exhaustive `match` on `Event`
outside this crate. Migration: add a `Event::ReinviteReceived { .. }` arm (or a
wildcard `_` arm, which also covers later additions).

This entry's file name needs the pull request number prefix
(`<pr>-reinvite-media-update.md`) before the PR Gate accepts it.
