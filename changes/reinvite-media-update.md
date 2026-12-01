---
section: Added
breaking: false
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
the call. Offer-bearing re-INVITEs already re-pointed the RTP session and are
unchanged, as are calls that never see a re-INVITE. Extra send-only streams
from `accept_streams` are still not touched by a re-INVITE.

The 2xx to a re-INVITE now carries the dialog's Contact header (RFC 3261
§13.3.1.4), as the 2xx to the initial INVITE already did.

This entry's file name needs the pull request number prefix
(`<pr>-reinvite-media-update.md`) before the PR Gate accepts it.
