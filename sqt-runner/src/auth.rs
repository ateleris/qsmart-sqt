// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Bearer-token authentication middleware (SRS-IF-006).
//!
//! The `OpenAPI` contract declares `bearerAuth` globally. This middleware
//! enforces it on every route except `GET /api/v1/health` (the unauthenticated
//! liveness probe). A request without a valid `Authorization: Bearer <token>`
//! header is rejected with `401` and a structured [`ErrorResponse`] body.

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sqt_types::{ApiError, ErrorCode, ErrorResponse};
use subtle::ConstantTimeEq as _;

/// Axum middleware: require `Authorization: Bearer <expected>` on the request.
///
/// The expected token is supplied as middleware state via
/// [`axum::middleware::from_fn_with_state`]. Requests that present the exact
/// token proceed; everything else gets a `401`. The tokens are compared in
/// constant time (#147), so the time the Runner takes to answer says nothing
/// about how much of a wrong token was right.
pub async fn require_bearer(
    State(expected): State<Arc<String>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if presented_token(&req).is_some_and(|presented| tokens_match(presented, &expected)) {
        next.run(req).await
    } else {
        unauthorized()
    }
}

/// Whether the presented token is the expected one, in constant time over the
/// bytes (#147). Only the *length* of the expected token is revealed: two
/// tokens of different lengths cannot match, so the byte comparison is skipped.
fn tokens_match(presented: &str, expected: &str) -> bool {
    let (presented, expected) = (presented.as_bytes(), expected.as_bytes());
    presented.len() == expected.len() && bool::from(presented.ct_eq(expected))
}

/// Extract the bearer token from the `Authorization` header, if present and
/// well-formed, and surrounding whitespace trimmed.
///
/// The `Bearer` scheme name is matched in any letter case and may be followed
/// by more than one space, as RFC 9110 §11.4 defines the credentials syntax
/// `auth-scheme [ 1*SP ... ]` (#147).
fn presented_token(req: &Request<Body>) -> Option<&str> {
    let header = req.headers().get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then_some(token)
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: ApiError {
                code: ErrorCode::Unauthorized,
                message: "missing or invalid bearer token".into(),
                details: None,
                timestamp: crate::now_iso(),
            },
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::get,
    };
    use tower::ServiceExt as _;

    use super::*;

    async fn ok() -> &'static str {
        "ok"
    }

    /// A minimal router with one protected route, for the header-parsing and
    /// comparison tests. The routes of the real server are tested on
    /// `crate::handlers::router` in `handlers`'s tests.
    fn app(token: &str) -> Router {
        let protected = Router::new().route("/protected", get(ok)).route_layer(
            axum::middleware::from_fn_with_state(Arc::new(token.to_string()), require_bearer),
        );
        Router::new().route("/health", get(ok)).merge(protected)
    }

    fn get_req(uri: &str, auth: Option<&str>) -> Request<Body> {
        let mut b = Request::builder().uri(uri);
        if let Some(a) = auth {
            b = b.header("authorization", a);
        }
        b.body(Body::empty()).unwrap()
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn protected_route_without_header_returns_401() {
        let resp = app("secret").oneshot(get_req("/protected", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn protected_route_with_wrong_token_returns_401() {
        let resp = app("secret").oneshot(get_req("/protected", Some("Bearer nope"))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn protected_route_with_correct_token_passes() {
        let resp =
            app("secret").oneshot(get_req("/protected", Some("Bearer secret"))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn protected_route_with_non_bearer_scheme_returns_401() {
        let resp =
            app("secret").oneshot(get_req("/protected", Some("Basic secret"))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn health_route_is_unauthenticated() {
        let resp = app("secret").oneshot(get_req("/health", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // --- Scheme, whitespace and comparison hardening (#147) -----------------

    /// The `Authorization` header is parsed as RFC 9110 defines it (#147): the
    /// scheme name in any letter case, one or more spaces after it, optional
    /// surrounding whitespace around the token — and nothing else is accepted.
    /// Verifies: SRS-INST-001
    #[test]
    fn the_bearer_scheme_is_matched_case_insensitively_with_one_or_more_spaces() {
        for header in [
            "Bearer secret",
            "bearer secret",
            "BEARER secret",
            "BeArEr secret",
            "Bearer  secret",
            "Bearer    secret",
            "Bearer secret  ",
        ] {
            let req = get_req("/protected", Some(header));
            assert_eq!(presented_token(&req), Some("secret"), "{header:?}");
        }
        // Not a bearer token: another scheme, no space after the scheme, the
        // scheme without a token, the token without a scheme, an empty header.
        for header in [
            "Basic secret",
            "Bearerx secret",
            "Bearersecret",
            "Bearer",
            "Bearer ",
            "Bearer    ",
            "secret",
            "",
        ] {
            let req = get_req("/protected", Some(header));
            assert_eq!(presented_token(&req), None, "{header:?}");
        }
        let no_header = get_req("/protected", None);
        assert_eq!(presented_token(&no_header), None);
    }

    /// A token is compared whole: a prefix, a suffix or a token of another
    /// length is not the token (#147). The comparison itself is constant time
    /// over the bytes ([`tokens_match`], `subtle`).
    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn only_the_whole_token_is_accepted() {
        let app = app("s3cr3t-token");
        for header in [
            "Bearer s3cr3t",
            "Bearer s3cr3t-token-and-more",
            "Bearer s3cr3t-tokeN",
            "Bearer s3cr3t-token ",
        ] {
            let resp = app.clone().oneshot(get_req("/protected", Some(header))).await.unwrap();
            let expected = if header.ends_with(' ') {
                StatusCode::OK // surrounding whitespace is trimmed off the token
            } else {
                StatusCode::UNAUTHORIZED
            };
            assert_eq!(resp.status(), expected, "{header:?}");
        }
        let resp = app.oneshot(get_req("/protected", Some("Bearer s3cr3t-token"))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn tokens_match_requires_equal_bytes_of_equal_length() {
        assert!(tokens_match("secret", "secret"));
        assert!(tokens_match("", ""));
        assert!(!tokens_match("secret", "secreT"));
        assert!(!tokens_match("secret", "secret "));
        assert!(!tokens_match("secre", "secret"));
        assert!(!tokens_match("secret", ""));
        // Every single-byte change of a long token is rejected.
        let token = "0123456789abcdef0123456789abcdef";
        for i in 0..token.len() {
            let mut altered = token.as_bytes().to_vec();
            altered[i] ^= 0x01;
            assert!(!tokens_match(std::str::from_utf8(&altered).unwrap(), token), "byte {i}");
        }
    }
}
