---
section: Added
breaking: false
---
An inbound INVITE that offers several audio m-lines can now be answered with
one labelled stream per m-line, each on its own RTP port.
`IncomingCall::offered_streams()` lists the audio m-lines (index, `a=label`,
direction, payload types), `IncomingCall::accept_streams(Vec<StreamAnswer>)`
answers them (unanswered, non-audio and non-plain-RTP m-lines get port 0), and
`SessionHandle::stream_audio_sender(label)` returns an `AudioSender` that feeds
one stream its own PCM. This is how a call recorder that offers separate
`recvonly` streams for the two sides of a call is answered with two `sendonly`
streams. `rvoip-sip-core` gains the RFC 4574 `a=label` attribute
(`sdp::attributes::parse_label`, `MediaDescription::label`, `.label()` on the
media builder).

The first audio m-line is the dialog's primary stream and negotiates exactly as
before; every other answered stream is a plain RTP/AVP PCMU or PCMA media-core
session of its own, owned by the dialog and released with it (the dialog keeps
its single media session, and `rtp_sessions` is not re-keyed). Receiving on the
extra streams is not supported, and a later re-INVITE renegotiates the primary
stream only: its SDP keeps every m-line, and the extra streams keep their port,
label, direction and remote address (see the re-INVITE entry). Calls accepted with `accept()` take the unchanged single-stream
path.

This entry's file name needs the pull request number prefix
(`<pr>-multi-stream-answers.md`) before the PR Gate accepts it.
