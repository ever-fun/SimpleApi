//! Classification of upstream failures.
//!
//! The gateway falls back to the next provider/model when an upstream reports
//! a rate limit, a daily-quota-like error, a server error, or a connection
//! failure. Quota-like errors additionally put the provider/model on a
//! cooldown (see `cooldown.rs`) because they do not clear in seconds.
//!
//! Limitation: quota detection is heuristic. Providers report quotas with
//! different statuses and messages, so this module matches a curated set of
//! common phrasings plus a status+keyword rule. See `is_quota_message`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// HTTP 429 without quota indications — transient, no cooldown.
    RateLimit,
    /// Daily/billing/usage quota — cooldown applies.
    Quota,
    /// HTTP 5xx (and unexpected 3xx) — upstream problem, try next.
    ServerError,
    /// 401/403 (non-quota) — bad key/permission on this provider, try next.
    Auth,
    /// 404 — model probably not available on this provider, try next.
    NotFound,
    /// Transport-level problem (DNS, connect, TLS, timeout, reset).
    Connection,
    /// Request-shaped errors (400/413/422): return to the client as-is;
    /// falling back would just repeat the same failure everywhere.
    BadRequest,
    /// Any other 4xx — provider-specific, skip this provider and try next.
    OtherClient,
}

impl Failure {
    /// Should the gateway try the next fallback entry?
    pub fn try_next(self) -> bool {
        !matches!(self, Failure::BadRequest)
    }

    pub fn label(self) -> &'static str {
        match self {
            Failure::RateLimit => "rate limited",
            Failure::Quota => "quota exceeded",
            Failure::ServerError => "server error",
            Failure::Auth => "auth/permission error",
            Failure::NotFound => "model not found",
            Failure::Connection => "connection failure",
            Failure::BadRequest => "bad request",
            Failure::OtherClient => "upstream client error",
        }
    }
}

/// Classify an upstream attempt (no extra quota patterns).
pub fn classify(curl_exit: i32, status: u16, body: &[u8]) -> Option<Failure> {
    classify_with(curl_exit, status, body, &[])
}

/// Classify an upstream attempt, also matching `extra_quota_patterns`
/// (case-insensitive substrings) as quota errors on 402/403/429 responses.
///
/// * `curl_exit` — nonzero when the transport itself failed (no usable HTTP
///   status); `0` when an HTTP response was received.
/// * `status` — HTTP status of the response (ignored when `curl_exit != 0`).
/// * `body` — response body (used for quota-message detection).
///
/// Returns `None` for successful (2xx) responses; callers handle success
/// before classifying, but the case is covered for completeness.
pub fn classify_with(
    curl_exit: i32,
    status: u16,
    body: &[u8],
    extra_quota_patterns: &[String],
) -> Option<Failure> {
    if curl_exit != 0 {
        return Some(Failure::Connection);
    }
    if (200..300).contains(&status) {
        return None;
    }
    Some(match status {
        400 | 413 | 422 => Failure::BadRequest,
        401 => Failure::Auth,
        402 => Failure::Quota, // Payment Required: billing quota
        403 => {
            if quota_like(status, body, extra_quota_patterns) {
                Failure::Quota
            } else {
                Failure::Auth
            }
        }
        404 => Failure::NotFound,
        408 => Failure::Connection,
        429 => {
            if quota_like(status, body, extra_quota_patterns) {
                Failure::Quota
            } else {
                Failure::RateLimit
            }
        }
        300..=399 => Failure::ServerError, // unexpected redirect: misconfig
        500..=599 => Failure::ServerError,
        _ => Failure::OtherClient, // e.g. 405/409/418/451/...
    })
}

/// Statuses where a body mentioning "quota" is taken as a real quota error
/// (as opposed to an ordinary rate limit).
fn status_implies_quota(status: u16, body: &[u8]) -> bool {
    matches!(status, 402 | 403 | 429) && contains_ci(body, "quota")
}

/// Quota-like when the body matches a known daily/quota phrasing, a
/// user-configured pattern (`server.quota_patterns`), or when a
/// quota-sensitive status (402/403/429) explicitly mentions a quota.
fn quota_like(status: u16, body: &[u8], extra_patterns: &[String]) -> bool {
    is_quota_message(body)
        || status_implies_quota(status, body)
        || extra_patterns
            .iter()
            .any(|p| !p.is_empty() && contains_ci(body, p))
}

/// Curated patterns that indicate a *daily* (or otherwise persistent usage)
/// quota rather than a transient rate limit.
///
/// NOTE: detection depends on how each provider words its errors. Patterns
/// are matched case-insensitively as plain substrings of the body.
pub fn is_quota_message(body: &[u8]) -> bool {
    const PATTERNS: &[&str] = &[
        // "daily ..." family
        "daily limit",
        "daily quota",
        "daily request",
        "daily free",
        "per day per",
        "requests per day",
        "reached your daily",
        "day limit exceeded",
        // generic quota / usage exhaustion
        "quota exceeded",
        "exceeded your quota",
        "exceeded your current quota",
        "insufficient_quota",
        "quotaexceeded",
        "quota_error",
        "resource_exhausted",
        "resource has been exhausted",
        "resource exhausted",
        "usage limit",
        "usage limit exceeded",
        "exceeded a usage limit",
        "not enough quota",
        "quota exhausted",
        "free tier limit",
        "limit reached for the free",
        "billing quota",
        "payment required",
    ];
    PATTERNS.iter().any(|p| contains_ci(body, p))
}

/// Case-insensitive substring search of `needle` in `hay`.
pub fn contains_ci(hay: &[u8], needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if hay.len() < needle.len() {
        return false;
    }
    let n = needle.as_bytes();
    let first = n[0].to_ascii_lowercase();
    let last = n[n.len() - 1].to_ascii_lowercase();
    let limit = hay.len() - n.len();
    for start in 0..=limit {
        if hay[start].to_ascii_lowercase() != first {
            continue;
        }
        if hay[start + n.len() - 1].to_ascii_lowercase() != last {
            continue;
        }
        if hay[start..start + n.len()]
            .iter()
            .zip(n.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == b.to_ascii_lowercase())
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(exit: i32, status: u16, body: &str) -> Failure {
        classify(exit, status, body.as_bytes()).expect("expected a failure classification")
    }

    #[test]
    fn success_classifies_as_none() {
        assert_eq!(classify(0, 200, b"{}"), None);
        assert_eq!(classify(0, 204, b""), None);
        assert_eq!(classify(0, 201, b""), None);
    }

    #[test]
    fn connection_failures_from_curl_exit() {
        for code in [6, 7, 28, 35, 52, 56] {
            assert_eq!(c(code, 0, ""), Failure::Connection, "exit {code}");
        }
    }

    #[test]
    fn plain_429_is_rate_limit() {
        assert_eq!(
            c(0, 429, r#"{"error":{"message":"Rate limit reached, please try again later"}}"#),
            Failure::RateLimit
        );
    }

    #[test]
    fn daily_quota_messages_detected() {
        let bodies = [
            r#"{"error":{"message":"Daily quota exceeded for this model. Try again tomorrow."}}"#,
            r#"{"error":{"message":"You have exceeded your daily requests rate limit"}}"#,
            r#"{"error":{"message":"Quota exceeded for quota metric 'generate_content_requests' and limit 'GenerateRequestsPerDayPerProject' }}"#,
            r#"{"error":{"message":"usage limit exceeded, upgrade your plan"}}"#,
            r#"{"error":{"message":"RESOURCE_EXHAUSTED: Resource has been exhausted (e.g. check quota)."}}"#,
            r#"{"error":{"message":"You exceeded your current quota, please check your plan and payment details."}}"#,
        ];
        for b in bodies {
            assert!(is_quota_message(b.as_bytes()), "should match: {b}");
            assert_eq!(c(0, 429, b), Failure::Quota, "body: {b}");
        }
    }

    #[test]
    fn quota_keyword_with_403() {
        assert_eq!(
            c(0, 403, r#"{"error":{"message":"Quota exceeded for this API key"}}"#),
            Failure::Quota
        );
        // plain permission error stays Auth
        assert_eq!(
            c(0, 403, r#"{"error":{"message":"Invalid API key provided"}}"#),
            Failure::Auth
        );
    }

    #[test]
    fn server_errors() {
        assert_eq!(c(0, 500, "oops"), Failure::ServerError);
        assert_eq!(c(0, 502, "bad gateway"), Failure::ServerError);
        assert_eq!(c(0, 503, "unavailable"), Failure::ServerError);
        assert_eq!(c(0, 302, ""), Failure::ServerError);
    }

    #[test]
    fn auth_and_not_found() {
        assert_eq!(c(0, 401, "bad key"), Failure::Auth);
        assert_eq!(c(0, 404, "model not found"), Failure::NotFound);
    }

    #[test]
    fn request_shaped_errors_stop_fallback() {
        assert_eq!(c(0, 400, "bad json"), Failure::BadRequest);
        assert_eq!(c(0, 413, "too big"), Failure::BadRequest);
        assert_eq!(c(0, 422, "invalid param"), Failure::BadRequest);
        assert!(!Failure::BadRequest.try_next());
        assert!(Failure::RateLimit.try_next());
        assert!(Failure::Quota.try_next());
        assert!(Failure::ServerError.try_next());
        assert!(Failure::Connection.try_next());
    }

    #[test]
    fn other_client_errors_try_next() {
        assert_eq!(c(0, 409, "conflict"), Failure::OtherClient);
        assert_eq!(c(0, 451, "legal"), Failure::OtherClient);
        assert!(Failure::OtherClient.try_next());
    }

    #[test]
    fn contains_ci_works() {
        assert!(contains_ci(b"DaIlY QuOtA", "daily quota"));
        assert!(!contains_ci(b"hello", "world"));
        assert!(!contains_ci(b"hi", "hello"));
        assert!(contains_ci(b"hello", ""));
    }

    #[test]
    fn extra_quota_patterns_are_configurable() {
        let body = br#"{"error":{"message":"plumbus budget exhausted for today"}}"#;
        // Built-in detection does not know this wording -> plain rate limit.
        assert_eq!(classify(0, 429, body), Some(Failure::RateLimit));
        // With a user-configured pattern it becomes a quota error.
        let extra = vec!["plumbus budget".to_string()];
        assert_eq!(
            classify_with(0, 429, body, &extra),
            Some(Failure::Quota)
        );
        // Case-insensitive.
        let extra = vec!["PLUMBUS Budget".to_string()];
        assert_eq!(
            classify_with(0, 403, body, &extra),
            Some(Failure::Quota)
        );
        // Patterns only apply to quota-sensitive statuses.
        assert_eq!(
            classify_with(0, 500, body, &extra),
            Some(Failure::ServerError)
        );
    }

    #[test]
    fn labels_are_stable() {
        assert_eq!(Failure::Quota.label(), "quota exceeded");
        assert_eq!(Failure::RateLimit.label(), "rate limited");
    }
}
