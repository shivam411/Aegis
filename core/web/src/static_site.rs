//! The tiny web server behind uploaded static sites (`aegis-daemon static-serve`).
//!
//! It serves one folder on `127.0.0.1:$PORT` and nothing else: no listings, no
//! dotfiles, no way out of the folder. Aegis's proxy puts the site's domain,
//! TLS and caching in front of it.

use axum::body::Body;
use axum::http::{header, HeaderValue, Method, Request, Response, StatusCode};
use axum::Router;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Serves `root` on `127.0.0.1:port` until the process is stopped.
pub async fn serve(root: PathBuf, port: u16) -> anyhow::Result<()> {
    let root = Arc::new(root.canonicalize()?);
    let app = Router::new().fallback(move |req: Request<Body>| {
        let root = root.clone();
        async move { respond(&root, req).await }
    });
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn respond(root: &Path, req: Request<Body>) -> Response<Body> {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }
    let head = *req.method() == Method::HEAD;
    let Some(path) = resolve(root, req.uri().path()) else {
        return not_found(root, head).await;
    };
    match tokio::fs::read(&path).await {
        Ok(data) => {
            let mut res = Response::new(if head {
                Body::empty()
            } else {
                Body::from(data.clone())
            });
            let headers = res.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(content_type(&path)),
            );
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(data.len()));
            common_headers(&mut res);
            res
        }
        Err(_) => not_found(root, head).await,
    }
}

/// The file a request path names, if it is inside `root`.
fn resolve(root: &Path, request_path: &str) -> Option<PathBuf> {
    let decoded = percent_decode(request_path)?;
    let mut rel = PathBuf::new();
    for part in decoded.split('/') {
        match part {
            "" | "." => {}
            // Dotfiles (.env, .git) and parent references are never served.
            p if p.starts_with('.') || p.contains('\\') || p.contains('\0') => return None,
            p => rel.push(p),
        }
    }
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let mut path = root.join(&rel);
    if path.is_dir() {
        path = path.join("index.html");
    } else if !path.exists() && path.extension().is_none() {
        // /about -> /about.html
        let with_ext = path.with_extension("html");
        if with_ext.is_file() {
            path = with_ext;
        }
    }
    // Symlinks cannot be uploaded, but check the final location anyway.
    let real = path.canonicalize().ok()?;
    (real.starts_with(root) && real.is_file()).then_some(real)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

async fn not_found(root: &Path, head: bool) -> Response<Body> {
    // A site may bring its own 404 page.
    if let Ok(page) = tokio::fs::read(root.join("404.html")).await {
        let mut res = Response::new(if head {
            Body::empty()
        } else {
            Body::from(page)
        });
        *res.status_mut() = StatusCode::NOT_FOUND;
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        common_headers(&mut res);
        return res;
    }
    plain(StatusCode::NOT_FOUND, "Not found")
}

fn plain(status: StatusCode, text: &'static str) -> Response<Body> {
    let mut res = Response::new(Body::from(text));
    *res.status_mut() = status;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    common_headers(&mut res);
    res
}

fn common_headers(res: &mut Response<Body>) {
    let h = res.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        "referrer-policy",
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    // Browsers may keep a copy but must ask whether it is still current.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("xml") => "application/xml",
        Some("txt") => "text/plain; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("pdf") => "application/pdf",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_cannot_leave_the_folder_or_reach_dotfiles() {
        let dir = std::env::temp_dir().join(format!("aegis-static-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("css")).unwrap();
        std::fs::write(dir.join("index.html"), "home").unwrap();
        std::fs::write(dir.join("about.html"), "about").unwrap();
        std::fs::write(dir.join("css/a.css"), "a").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        let root = dir.canonicalize().unwrap();
        let name = |p: Option<PathBuf>| p.map(|p| p.strip_prefix(&root).unwrap().to_path_buf());
        assert_eq!(name(resolve(&root, "/")), Some("index.html".into()));
        assert_eq!(name(resolve(&root, "/about")), Some("about.html".into()));
        assert_eq!(
            name(resolve(&root, "/css/a.css")),
            Some(PathBuf::from("css").join("a.css"))
        );
        for bad in [
            "/.env",
            "/../x",
            "/%2e%2e/x",
            "/css/../.env",
            "/a%00b",
            "/..%2f..%2fetc/passwd",
            "/nope",
        ] {
            assert!(resolve(&root, bad).is_none(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
