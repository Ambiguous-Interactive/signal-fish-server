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
