//! Rate limiting of the public endpoints.

use std::{
    collections::HashMap,
    hash::{BuildHasher, Hash, Hasher, RandomState},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};

const WINDOW: Duration = Duration::from_secs(5);
const LIMIT: u32 = 5;
const POLICY: &str = "5;w=5";

/// Limits every route of the router, by client, method and path.
pub fn limited(router: Router) -> Router {
    router.layer(middleware::from_fn_with_state(Arc::new(RateLimiter::default()), rate_limit))
}

/// Fixed-window limiter. Clients are told apart by a keyed hash, so that a request does not allocate anything.
#[derive(Default)]
struct RateLimiter {
    hasher: RandomState,
    windows: Mutex<Windows>,
}

#[derive(Default)]
struct Windows {
    /// Start of the window, and hits since then.
    by_client: HashMap<u64, (Instant, u32)>,
    swept_at: Option<Instant>,
}

impl RateLimiter {
    fn key(&self, request: &Request) -> u64 {
        let mut hasher = self.hasher.build_hasher();
        request.headers().get("CF-Connecting-IP").hash(&mut hasher);
        request.method().hash(&mut hasher);
        request.uri().path().hash(&mut hasher);
        hasher.finish()
    }

    /// Counts a hit; returns the hits in the current window and the time until it resets.
    fn hit(&self, key: u64, now: Instant) -> (u32, Duration) {
        let mut windows = self.windows.lock().unwrap();
        // The elapsed windows only take up memory: no need to look for them each time
        if windows.swept_at.is_none_or(|swept_at| now - swept_at >= WINDOW) {
            windows.by_client.retain(|_, (started_at, _)| now.duration_since(*started_at) < WINDOW);
            windows.by_client.shrink_to(64);
            windows.swept_at = Some(now);
        }

        let (started_at, hits) = windows.by_client.entry(key).or_insert((now, 0));
        if now.duration_since(*started_at) >= WINDOW {
            (*started_at, *hits) = (now, 0);
        }
        *hits = hits.saturating_add(1);
        (*hits, WINDOW - now.duration_since(*started_at))
    }
}

async fn rate_limit(State(limiter): State<Arc<RateLimiter>>, request: Request, next: Next) -> Response {
    let (hits, reset) = limiter.hit(limiter.key(&request), Instant::now());
    let reset = HeaderValue::from(reset.as_millis().div_ceil(1000) as u64);

    let limited = hits > LIMIT;
    let mut response = if limited {
        let body = r#"{"code":429,"message":"Too many requests, please try again later."}"#;
        (StatusCode::TOO_MANY_REQUESTS, [(header::CONTENT_TYPE, "application/json")], body).into_response()
    } else {
        next.run(request).await
    };

    let headers = response.headers_mut();
    headers.insert("ratelimit-policy", HeaderValue::from_static(POLICY));
    headers.insert("ratelimit-limit", HeaderValue::from(LIMIT));
    headers.insert("ratelimit-remaining", HeaderValue::from(LIMIT.saturating_sub(hits)));
    headers.insert("ratelimit-reset", reset.clone());
    if limited {
        headers.insert(header::RETRY_AFTER, reset);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_resets_after_the_window() {
        let limiter = RateLimiter::default();
        let start = Instant::now();
        for hits in 1..=6 {
            assert_eq!(limiter.hit(1, start).0, hits);
        }
        assert_eq!(limiter.hit(2, start + WINDOW / 2).0, 1);
        assert_eq!(limiter.hit(1, start + WINDOW).0, 1);
        // Swept in the meantime: the window of the other client is still counted from its own start
        assert_eq!(limiter.hit(2, start + WINDOW).0, 2);
        assert_eq!(limiter.hit(2, start + WINDOW * 3 / 2).0, 1);
    }

    #[test]
    fn clients_methods_and_paths_are_told_apart() {
        let limiter = RateLimiter::default();
        let key = |ip: &str, method: &str, uri: &str| {
            let request = Request::builder().method(method).uri(uri).header("CF-Connecting-IP", ip);
            limiter.key(&request.body(axum::body::Body::empty()).unwrap())
        };
        let reference = key("1.1.1.1", "GET", "/");
        assert_eq!(reference, key("1.1.1.1", "GET", "/?format=json"));
        for other in [key("2.2.2.2", "GET", "/"), key("1.1.1.1", "HEAD", "/"), key("1.1.1.1", "GET", "/a")] {
            assert_ne!(reference, other);
        }
    }
}
