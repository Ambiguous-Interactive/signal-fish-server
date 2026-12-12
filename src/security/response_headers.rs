//! Optional security headers on every HTTP response (#1994).
//!
//! The origin nginx adds five headers to every response with `always`, so
//! error responses carry them too. With `security.security_headers` on, the
//! server adds the same names and values itself, as the outermost layer, so
//! the 101 upgrade, the origin gate's 403 and 404, and every route's response
//! all carry them.

use axum::http::header::{
    HeaderName, HeaderValue, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::response::Response;
use axum::Router;

/// The headers and values that signal-fish-cloud's origin bootstrap scripts
/// give nginx, byte for byte.
pub const SECURITY_HEADERS: [(HeaderName, &str); 5] = [
    (X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (X_FRAME_OPTIONS, "DENY"),
    (REFERRER_POLICY, "strict-origin-when-cross-origin"),
    (CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
    (
        HeaderName::from_static("permissions-policy"),
        "camera=(), microphone=(), geolocation=()",
    ),
];

/// Add the security headers to every response of `router` when `enabled`.
/// Call it after every other layer, so the headers cover their responses.
pub fn apply<S>(router: Router<S>, enabled: bool) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    if enabled {
        router.layer(axum::middleware::map_response(add_security_headers))
    } else {
        router
    }
}

async fn add_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in SECURITY_HEADERS {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    fn router(enabled: bool) -> Router {
        let routes = Router::new()
            .route("/ok", get(|| async { "ok" }))
            .route("/teapot", get(|| async { StatusCode::IM_A_TEAPOT }));
        apply(routes, enabled)
    }

    async fn headers_of(enabled: bool, path: &str) -> axum::http::HeaderMap {
        let request = Request::get(path)
            .body(Body::empty())
            .expect("test request");
        match router(enabled).oneshot(request).await {
            Ok(response) => response.headers().clone(),
            Err(never) => match never {},
        }
    }

    #[tokio::test]
    async fn enabled_headers_cover_every_status() {
        for path in ["/ok", "/teapot", "/no-such-path"] {
            let headers = headers_of(true, path).await;
            for (name, value) in SECURITY_HEADERS {
                assert_eq!(
                    headers.get(&name).map(|v| v.as_bytes()),
                    Some(value.as_bytes()),
                    "{path} {name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn disabled_headers_add_nothing() {
        let headers = headers_of(false, "/ok").await;
        for (name, _) in SECURITY_HEADERS {
            assert!(headers.get(&name).is_none(), "{name}");
        }
    }
}
