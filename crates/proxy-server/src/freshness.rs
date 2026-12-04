use crate::cache_layer::parse_cache_control;
use axum::http::{response::Parts, HeaderMap};
use bytes::Bytes;
use colander_cache::traits::CachedResponse;
use std::time::{Duration, Instant, SystemTime};

pub struct Freshness {
    age_seconds: u64,
    age_measured_at: Instant,
    ttl: Duration,
}

impl Freshness {
    pub fn from_headers(
        headers: &HeaderMap,
        default_ttl: Duration,
        received_wall: SystemTime,
        received_at: Instant,
        response_delay: Duration,
    ) -> Option<Self> {
        if headers.contains_key("set-cookie")
            || headers.contains_key("vary")
            || headers.contains_key("content-range")
            || headers.values().any(|value| value.to_str().is_err())
        {
            return None;
        }
        let directives = headers
            .get_all("cache-control")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(",");
        let control = parse_cache_control(&directives);
        if !control.cacheable {
            return None;
        }

        let date = header_or(headers, "date", received_wall, |s| {
            httpdate::parse_http_date(s).ok()
        })?;
        let lifetime = match control.max_age {
            Some(max_age) => max_age,
            None => header_or(headers, "expires", default_ttl, |s| {
                httpdate::parse_http_date(s).ok()?.duration_since(date).ok()
            })?,
        };
        let upstream_age = header_or(headers, "age", Duration::ZERO, |s| {
            if !s.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            s.parse().ok().map(Duration::from_secs)
        })?;
        let apparent_age = received_wall.duration_since(date).unwrap_or_default();
        let age = apparent_age.max(upstream_age.saturating_add(response_delay));
        if age >= lifetime {
            return None;
        }

        // Age is transmitted in whole seconds. Anchor its counter at the last
        // whole second so later hits and expiration keep the fractional time too.
        let age_seconds = age.as_secs();
        let fraction = age - Duration::from_secs(age_seconds);
        let age_measured_at = received_at.checked_sub(fraction).unwrap_or(received_at);
        Some(Self {
            age_seconds,
            age_measured_at,
            ttl: (lifetime - age) + (received_at - age_measured_at),
        })
    }

    pub fn into_entry(self, parts: &Parts, body: Bytes) -> Option<CachedResponse> {
        if self.age_measured_at.elapsed() >= self.ttl {
            return None;
        }
        let mut headers: Vec<_> = parts
            .headers
            .iter()
            .filter(|(name, _)| *name != "age")
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
            .collect();
        headers.push(("age".to_owned(), self.age_seconds.to_string()));
        Some(CachedResponse {
            status: parts.status.as_u16(),
            headers,
            body,
            inserted_at: self.age_measured_at,
            ttl: self.ttl,
        })
    }
}

/// A missing field gets its default. An invalid or repeated field prevents storage.
fn header_or<T>(
    headers: &HeaderMap,
    name: &'static str,
    default: T,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Option<T> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Some(default);
    };
    if values.next().is_some() {
        return None;
    }
    parse(value.to_str().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderValue, Response};

    const DATE: &str = "Sun, 06 Nov 1994 08:49:37 GMT";
    const EXPIRES: &str = "Sun, 06 Nov 1994 08:50:37 GMT";

    #[test]
    fn expires_uses_date_and_counts_the_larger_age_once() {
        let (mut parts, _) = Response::builder()
            .header("date", DATE)
            .header("expires", EXPIRES)
            .header("age", "10")
            .body(())
            .unwrap()
            .into_parts();
        let date = httpdate::parse_http_date(DATE).unwrap();
        let now = Instant::now();
        let delay = Duration::from_secs(2);
        for (elapsed, age) in [(5, 12), (30, 30)] {
            let received = date + Duration::from_secs(elapsed);
            let fresh =
                Freshness::from_headers(&parts.headers, Duration::ZERO, received, now, delay)
                    .unwrap();
            assert_eq!(fresh.age_seconds, age);
            assert_eq!(fresh.ttl, Duration::from_secs(60 - age));
        }
        parts.headers.remove("date");
        let received = date + Duration::from_secs(20);
        let fresh =
            Freshness::from_headers(&parts.headers, Duration::ZERO, received, now, delay).unwrap();
        assert_eq!(fresh.ttl, Duration::from_secs(28));
    }

    #[test]
    fn buffering_preserves_fractional_age_and_the_expiration_deadline() {
        let (parts, _) = Response::builder()
            .header("cache-control", "max-age=60")
            .header("age", "4")
            .body(())
            .unwrap()
            .into_parts();
        let wall = SystemTime::now();
        let now = Instant::now();
        let delay = Duration::from_millis(500);
        let received = now - Duration::from_millis(750);
        let fresh =
            Freshness::from_headers(&parts.headers, Duration::ZERO, wall, received, delay).unwrap();
        let entry = fresh.into_entry(&parts, Bytes::new()).unwrap();
        assert_eq!(entry.inserted_at, received - delay);
        assert_eq!(entry.ttl, Duration::from_secs(56));
        assert_eq!(entry.headers.iter().filter(|(k, _)| k == "age").count(), 1);

        let received = now - Duration::from_secs(56);
        let fresh =
            Freshness::from_headers(&parts.headers, Duration::ZERO, wall, received, delay).unwrap();
        assert!(fresh.into_entry(&parts, Bytes::new()).is_none());
    }

    #[test]
    fn ambiguous_or_malformed_freshness_fields_bypass_storage() {
        let received = httpdate::parse_http_date(DATE).unwrap();
        for (name, values) in [
            ("date", vec!["invalid"]),
            ("date", vec![DATE, DATE]),
            ("expires", vec![EXPIRES, EXPIRES]),
            ("age", vec!["+5"]),
            ("age", vec!["1", "2"]),
        ] {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(name, HeaderValue::from_static(value));
            }
            assert!(
                Freshness::from_headers(
                    &headers,
                    Duration::from_secs(60),
                    received,
                    Instant::now(),
                    Duration::ZERO
                )
                .is_none(),
                "{name}"
            );
        }
    }
}
