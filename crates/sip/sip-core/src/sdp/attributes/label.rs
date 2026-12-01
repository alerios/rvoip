//! SDP Label Attribute Parser
//!
//! Implements the parser for the `label` attribute defined in RFC 4574.
//! Format: `a=label:<token>`
//!
//! A label names one media stream so an application can tell streams of the
//! same type apart (for example the `caller` and `handler` audio streams of a
//! call-recording session). The label is carried as the generic attribute
//! `ParsedAttribute::Value("label", <token>)`; [`MediaDescription::label`]
//! reads it back.
//!
//! [`MediaDescription::label`]: crate::types::sdp::MediaDescription::label

use crate::error::{Error, Result};

/// Parses a label attribute value: `a=label:<token>`.
///
/// The value is trimmed. RFC 4574 types it as a `token`, so an empty value,
/// embedded whitespace, or control characters are rejected.
pub fn parse_label(value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(Error::SdpParsingError("Empty label value".to_string()));
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || !c.is_ascii())
    {
        return Err(Error::SdpParsingError(format!(
            "Label contains whitespace, control or non-ASCII characters: {value}"
        )));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_simple_tokens() {
        assert_eq!(parse_label("caller").unwrap(), "caller");
        assert_eq!(parse_label(" handler ").unwrap(), "handler");
        assert_eq!(parse_label("leg-1.a").unwrap(), "leg-1.a");
    }

    #[test]
    fn rejects_empty_and_spaced_values() {
        assert!(parse_label("").is_err());
        assert!(parse_label("   ").is_err());
        assert!(parse_label("two words").is_err());
        assert!(parse_label("tab\tbed").is_err());
    }
}
