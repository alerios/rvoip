//! Answering one INVITE with several labelled audio streams.
//!
//! An offer may carry several audio m-lines, each named by an `a=label`
//! (RFC 4574) so the two ends can tell them apart: a call recorder, for
//! example, offers one `recvonly` stream for each side of a conversation.
//! [`IncomingCall::offered_streams`](crate::api::incoming::IncomingCall::offered_streams)
//! lists them, [`IncomingCall::accept_streams`](crate::api::incoming::IncomingCall::accept_streams)
//! answers each on its own RTP port, and
//! [`SessionHandle::stream_audio_sender`](crate::api::handle::SessionHandle::stream_audio_sender)
//! feeds one stream its own PCM.
//!
//! A call that is accepted with [`IncomingCall::accept`](crate::api::incoming::IncomingCall::accept)
//! is untouched by this module.

use std::collections::HashSet;
use std::str::FromStr;

use rvoip_sip_core::sdp::attributes::MediaDirection;
use rvoip_sip_core::types::sdp::SdpSession;

use crate::errors::{Result, SessionError};

/// Direction of one media stream, from the point of view of the endpoint that
/// states it (RFC 3264 section 5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamDirection {
    /// The endpoint only sends on this stream.
    SendOnly,
    /// The endpoint only receives on this stream.
    RecvOnly,
    /// The endpoint sends and receives.
    SendRecv,
    /// Nothing flows.
    Inactive,
}

impl From<MediaDirection> for StreamDirection {
    fn from(direction: MediaDirection) -> Self {
        match direction {
            MediaDirection::SendOnly => Self::SendOnly,
            MediaDirection::RecvOnly => Self::RecvOnly,
            MediaDirection::SendRecv => Self::SendRecv,
            MediaDirection::Inactive => Self::Inactive,
        }
    }
}

impl From<StreamDirection> for MediaDirection {
    fn from(direction: StreamDirection) -> Self {
        match direction {
            StreamDirection::SendOnly => Self::SendOnly,
            StreamDirection::RecvOnly => Self::RecvOnly,
            StreamDirection::SendRecv => Self::SendRecv,
            StreamDirection::Inactive => Self::Inactive,
        }
    }
}

impl StreamDirection {
    /// Whether an answer in `self` is a legal reply (RFC 3264 section 6.1) to
    /// an offer in `offered`.
    fn answers(self, offered: StreamDirection) -> bool {
        match (offered, self) {
            (_, Self::Inactive) => true,
            (Self::Inactive, _) => false,
            (Self::SendRecv, _) => true,
            (Self::SendOnly, Self::RecvOnly) => true,
            (Self::RecvOnly, Self::SendOnly) => true,
            _ => false,
        }
    }
}

/// One audio m-line of an offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedStream {
    /// Position of the m-line in the offer, counting every media section
    /// (audio or not) from zero. This is the key an answer refers to.
    pub index: usize,
    /// The `a=label` of the m-line, if it has one.
    pub label: Option<String>,
    /// The direction the offerer asked for (the media-level attribute, else
    /// the session-level one, else `sendrecv`).
    pub direction: StreamDirection,
    /// The static or dynamic RTP payload types the m-line offers, in order.
    pub codecs: Vec<u8>,
}

/// The answer to one [`OfferedStream`].
///
/// Offered audio streams that get no `StreamAnswer` are rejected with port 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamAnswer {
    /// The [`OfferedStream::index`] being answered.
    pub index: usize,
    /// The label this stream is answered under (echoed as `a=label` and used
    /// to pick the stream in
    /// [`SessionHandle::stream_audio_sender`](crate::api::handle::SessionHandle::stream_audio_sender)).
    pub label: String,
    /// The direction of the answer; it must be a legal reply to the offered
    /// direction.
    pub direction: StreamDirection,
}

/// The audio m-lines of `sdp`. Returns an empty list when `sdp` does not parse.
pub(crate) fn offered_streams(sdp: &str) -> Vec<OfferedStream> {
    let Ok(session) = SdpSession::from_str(sdp) else {
        return Vec::new();
    };
    session
        .media_descriptions
        .iter()
        .enumerate()
        .filter(|(_, media)| media.media.eq_ignore_ascii_case("audio"))
        .map(|(index, media)| OfferedStream {
            index,
            label: media.label().map(str::to_string),
            direction: media
                .direction
                .or(session.direction)
                .map(StreamDirection::from)
                .unwrap_or(StreamDirection::SendRecv),
            codecs: media
                .formats
                .iter()
                .filter_map(|format| format.parse().ok())
                .collect(),
        })
        .collect()
}

/// Check `answers` against the offer before anything is allocated.
pub(crate) fn validate_answers(offer: &[OfferedStream], answers: &[StreamAnswer]) -> Result<()> {
    if answers.is_empty() {
        return Err(SessionError::InvalidInput(
            "accept_streams needs at least one stream answer".to_string(),
        ));
    }
    let Some(primary) = offer.first() else {
        return Err(SessionError::InvalidInput(
            "the offer has no audio stream to answer".to_string(),
        ));
    };
    let mut indices = HashSet::new();
    let mut labels = HashSet::new();
    for answer in answers {
        let Some(offered) = offer.iter().find(|s| s.index == answer.index) else {
            return Err(SessionError::InvalidInput(format!(
                "stream {} is not an audio m-line of the offer",
                answer.index
            )));
        };
        if !indices.insert(answer.index) {
            return Err(SessionError::InvalidInput(format!(
                "stream {} is answered twice",
                answer.index
            )));
        }
        if rvoip_sip_core::sdp::attributes::parse_label(&answer.label).is_err() {
            return Err(SessionError::InvalidInput(format!(
                "stream {} has an invalid label",
                answer.index
            )));
        }
        if !labels.insert(answer.label.as_str()) {
            return Err(SessionError::InvalidInput(format!(
                "label `{}` is used by more than one stream",
                answer.label
            )));
        }
        if !answer.direction.answers(offered.direction) {
            return Err(SessionError::InvalidInput(format!(
                "stream {} cannot be answered {:?} to an offer of {:?}",
                answer.index, answer.direction, offered.direction
            )));
        }
    }
    if !indices.contains(&primary.index) {
        return Err(SessionError::InvalidInput(
            "the first audio stream of the offer must be answered".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFER: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
        a=recvonly\r\n\
        m=audio 4000 RTP/AVP 0 8\r\na=label:caller\r\n\
        m=video 4002 RTP/AVP 96\r\n\
        m=audio 4004 RTP/AVP 0\r\na=sendrecv\r\na=label:handler\r\n";

    #[test]
    fn lists_audio_m_lines_with_their_media_section_index() {
        let streams = offered_streams(OFFER);
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].index, 0);
        assert_eq!(streams[0].label.as_deref(), Some("caller"));
        assert_eq!(streams[0].direction, StreamDirection::RecvOnly);
        assert_eq!(streams[0].codecs, vec![0, 8]);
        assert_eq!(streams[1].index, 2);
        assert_eq!(streams[1].direction, StreamDirection::SendRecv);
    }

    fn answer(index: usize, label: &str, direction: StreamDirection) -> StreamAnswer {
        StreamAnswer {
            index,
            label: label.to_string(),
            direction,
        }
    }

    #[test]
    fn answers_are_checked_against_the_offer() {
        let offer = offered_streams(OFFER);
        let ok = [
            answer(0, "caller", StreamDirection::SendOnly),
            answer(2, "handler", StreamDirection::SendOnly),
        ];
        assert!(validate_answers(&offer, &ok).is_ok());
        // Unknown index, duplicate label, illegal direction, primary missing.
        for bad in [
            vec![answer(1, "x", StreamDirection::SendOnly)],
            vec![
                answer(0, "a", StreamDirection::SendOnly),
                answer(2, "a", StreamDirection::SendOnly),
            ],
            vec![answer(0, "a", StreamDirection::RecvOnly)],
            vec![answer(2, "a", StreamDirection::SendOnly)],
            vec![],
        ] {
            assert!(validate_answers(&offer, &bad).is_err(), "{bad:?}");
        }
    }
}
