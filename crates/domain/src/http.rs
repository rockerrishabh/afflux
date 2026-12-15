use serde::{Deserialize, Serialize};

/// RFC 9110 strong representation metadata for safe resume & link refresh validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepresentationIdentity {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub total_len: Option<u64>,
}

impl RepresentationIdentity {
    /// RFC 9110 §8.8.3 / §13.1.5: weak ETags (`W/"..."`) cannot validate `If-Range`.
    #[must_use]
    pub fn strong_etag(&self) -> Option<&str> {
        let tag = self.etag.as_deref()?.trim();
        if tag.is_empty() || tag.starts_with("W/") || tag.starts_with("w/") {
            return None;
        }
        Some(tag)
    }

    #[must_use]
    pub fn has_trustworthy_range_validator(&self) -> bool {
        self.strong_etag().is_some()
            || self
                .last_modified
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty())
    }

    /// Preferred validator value for `If-Range`: strong ETag first, else Last-Modified.
    #[must_use]
    pub fn if_range_value(&self) -> Option<&str> {
        self.strong_etag().or_else(|| {
            self.last_modified
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
    }

    /// Verifies that a subsequent response or refreshed URL matches the same server representation.
    #[must_use]
    pub fn matches_equivalent(&self, other: &Self) -> bool {
        if let (Some(expected_len), Some(actual_len)) = (self.total_len, other.total_len)
            && expected_len != actual_len
        {
            return false;
        }

        match (self.strong_etag(), other.strong_etag()) {
            (Some(a), Some(b)) => return a == b,
            (Some(_), None) | (None, Some(_)) => return false,
            (None, None) => {}
        }

        match (
            self.last_modified
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            other
                .last_modified
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(a), Some(b)) => {
                a == b && self.total_len.is_some() && self.total_len == other.total_len
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRangeResponse {
    pub status: u16,
    pub content_range_start: Option<u64>,
    pub content_range_end_inclusive: Option<u64>,
    pub content_range_total: Option<u64>,
    pub content_encoding: Option<String>,
    pub identity: RepresentationIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeDecision {
    AcceptPartial,
    RestartFull,
    FallbackSingleStream,
    RevalidateCompletion,
    RejectSegment,
}

/// Evaluates an HTTP response to a ranged request `[expected_start, expected_end_exclusive)`.
#[must_use]
pub fn evaluate_ranged_response(
    prior: &RepresentationIdentity,
    expected_start: u64,
    expected_end_exclusive: Option<u64>,
    resp: &HttpRangeResponse,
) -> ResumeDecision {
    if let Some(enc) = resp.content_encoding.as_deref() {
        let enc = enc.trim().to_ascii_lowercase();
        if !enc.is_empty() && enc != "identity" {
            return ResumeDecision::FallbackSingleStream;
        }
    }

    match resp.status {
        206 => {
            if !prior.has_trustworthy_range_validator() || !prior.matches_equivalent(&resp.identity)
            {
                return ResumeDecision::RestartFull;
            }
            let (Some(start), Some(end_inc), Some(total)) = (
                resp.content_range_start,
                resp.content_range_end_inclusive,
                resp.content_range_total,
            ) else {
                return ResumeDecision::RejectSegment;
            };
            if start != expected_start || end_inc < start || end_inc >= total {
                return ResumeDecision::RejectSegment;
            }
            if let Some(prior_total) = prior.total_len
                && total != prior_total
            {
                return ResumeDecision::RestartFull;
            }
            if let Some(exp_end) = expected_end_exclusive
                && exp_end > total
            {
                return ResumeDecision::RestartFull;
            }
            ResumeDecision::AcceptPartial
        }
        200 => ResumeDecision::RestartFull,
        416 => ResumeDecision::RevalidateCompletion,
        _ => ResumeDecision::RejectSegment,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_weak_etag_for_if_range_and_same_size_changed_etag() {
        let weak = RepresentationIdentity {
            etag: Some("W/\"123\"".to_owned()),
            last_modified: None,
            total_len: Some(1000),
        };
        assert_eq!(weak.strong_etag(), None);
        assert_eq!(weak.if_range_value(), None);

        let v1 = RepresentationIdentity {
            etag: Some("\"v1\"".to_owned()),
            last_modified: None,
            total_len: Some(1000),
        };
        let v2_same_size = RepresentationIdentity {
            etag: Some("\"v2\"".to_owned()),
            last_modified: None,
            total_len: Some(1000),
        };
        assert!(!v1.matches_equivalent(&v2_same_size));

        let resp = HttpRangeResponse {
            status: 206,
            content_range_start: Some(500),
            content_range_end_inclusive: Some(999),
            content_range_total: Some(1000),
            content_encoding: None,
            identity: v2_same_size,
        };
        assert_eq!(
            evaluate_ranged_response(&v1, 500, Some(1000), &resp),
            ResumeDecision::RestartFull
        );
    }

    #[test]
    fn rejects_200_append_and_unexpected_content_encoding() {
        let v1 = RepresentationIdentity {
            etag: Some("\"v1\"".to_owned()),
            last_modified: None,
            total_len: Some(1000),
        };
        let resp_200 = HttpRangeResponse {
            status: 200,
            content_range_start: None,
            content_range_end_inclusive: None,
            content_range_total: None,
            content_encoding: None,
            identity: v1.clone(),
        };
        assert_eq!(
            evaluate_ranged_response(&v1, 500, Some(1000), &resp_200),
            ResumeDecision::RestartFull
        );

        let resp_gzip = HttpRangeResponse {
            status: 206,
            content_range_start: Some(500),
            content_range_end_inclusive: Some(999),
            content_range_total: Some(1000),
            content_encoding: Some("gzip".to_owned()),
            identity: v1.clone(),
        };
        assert_eq!(
            evaluate_ranged_response(&v1, 500, Some(1000), &resp_gzip),
            ResumeDecision::FallbackSingleStream
        );
    }
}
