use std::ops::Range;

use axum::{
    body::Body,
    extract::Path,
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
};

const CACHE: &str = "public, max-age=3600";
const DEMO: &[u8] = include_bytes!("web/site/lintdrive-demo.mp4");

pub async fn page() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store, no-transform")],
        Html(include_str!("web/landing.html")),
    )
}

pub async fn asset(Path(file): Path<String>) -> Response {
    let (mime, data): (&str, &[u8]) = match file.as_str() {
        "site.css" => (
            "text/css; charset=utf-8",
            include_bytes!("web/site/site.css"),
        ),
        "site.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("web/site/site.js"),
        ),
        "favicon.svg" => ("image/svg+xml", include_bytes!("web/site/favicon.svg")),
        "brief.webp" => ("image/webp", include_bytes!("web/site/brief.webp")),
        "inter.woff2" => ("font/woff2", include_bytes!("web/site/inter.woff2")),
        "inter-latin.woff2" => ("font/woff2", include_bytes!("web/site/inter-latin.woff2")),
        "Inter-LICENSE.txt" => (
            "text/plain; charset=utf-8",
            include_bytes!("web/site/Inter-LICENSE.txt"),
        ),
        "folder.jpg" => ("image/jpeg", include_bytes!("web/site/folder.jpg")),
        "folder-small.jpg" => ("image/jpeg", include_bytes!("web/site/folder-small.jpg")),
        "workspace.jpg" => ("image/jpeg", include_bytes!("web/site/workspace.jpg")),
        "film-poster.jpg" => ("image/jpeg", include_bytes!("web/site/film-poster.jpg")),
        "walkthrough.vtt" => (
            "text/vtt; charset=utf-8",
            include_bytes!("web/site/walkthrough.vtt"),
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    (
        [(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, CACHE)],
        data,
    )
        .into_response()
}

pub async fn demo(headers: HeaderMap) -> Response {
    let len = DEMO.len();
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(header::ACCEPT_RANGES, "bytes");
    let requested = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes="))
        .filter(|value| !value.contains(',') && !headers.contains_key(header::IF_RANGE));
    let range = if let Some(requested) = requested {
        let Some(range) = byte_range(requested, len) else {
            return response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap();
        };
        response = response.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{len}", range.start, range.end - 1),
        );
        range
    } else {
        0..len
    };
    response
        .header(header::CACHE_CONTROL, CACHE)
        .header(header::CONTENT_LENGTH, range.len())
        .body(Body::from(&DEMO[range]))
        .unwrap()
}

fn byte_range(requested: &str, len: usize) -> Option<Range<usize>> {
    let (start, end) = requested.split_once('-')?;
    let decimal = |s: &str| {
        (!s.is_empty() && s.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| s.parse::<usize>().unwrap_or(usize::MAX))
    };
    if start.is_empty() {
        let suffix = decimal(end)?;
        return (suffix > 0 && len > 0).then_some(len.saturating_sub(suffix)..len);
    }
    let start = decimal(start)?;
    let end = if end.is_empty() {
        len
    } else {
        decimal(end)?.saturating_add(1).min(len)
    };
    (start < end).then_some(start..end)
}

#[cfg(test)]
mod tests {
    use super::byte_range;

    #[test]
    fn movie_range_supports_seeking_and_suffix_reads() {
        assert_eq!(byte_range("0-1", 20), Some(0..2));
        assert_eq!(byte_range("8-", 20), Some(8..20));
        assert_eq!(byte_range("-2", 20), Some(18..20));
        assert_eq!(byte_range("19-200", 20), Some(19..20));
        assert_eq!(byte_range("-200", 20), Some(0..20));
        for invalid in ["-", "-0", "20-", "17-13", "5-x", "x-1", "+2-3"] {
            assert_eq!(byte_range(invalid, 20), None);
        }
    }
}
