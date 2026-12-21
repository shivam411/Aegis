//! Static sites: upload a page, get an app that serves it.
#![cfg(unix)]

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

async fn login(api: &Api) -> (String, String) {
    let res = aegis_web::router(api.state.clone())
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header("host", "127.0.0.1:8420")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": ADMIN_PASSWORD}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = res.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    (cookie, body["csrf_token"].as_str().unwrap().to_string())
}

async fn upload(
    api: &Api,
    who: &(String, String),
    method: &str,
    uri: &str,
    body: &[u8],
) -> (StatusCode, Value) {
    let res = aegis_web::router(api.state.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "127.0.0.1:8420")
                .header("cookie", &who.0)
                .header("x-csrf-token", &who.1)
                .header("content-type", "application/octet-stream")
                .body(Body::from(body.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_page_becomes_a_site_and_a_bad_upload_changes_nothing() {
    let api = api().await;
    let who = login(&api).await;

    let (status, body) = upload(
        &api,
        &who,
        "POST",
        "/api/v1/sites?name=landing&domain=landing.example.com&filename=index.html",
        b"<h1>hello</h1>",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let project = &body["project"];
    assert_eq!(project["name"], "landing");
    assert!(project["settings"]["start_command"]
        .as_str()
        .unwrap()
        .contains("static-serve"));
    let (status, domains) =
        upload(&api, &who, "GET", "/api/v1/projects/landing/domains", b"").await;
    assert_eq!(status, StatusCode::OK, "{domains}");
    assert_eq!(domains[0]["domain"], "landing.example.com");
    assert!(body["deployment_id"].as_str().is_some());

    // The files are where the next deployment will copy them from.
    let dir = api
        .data_dir()
        .join("sites")
        .join(project["id"].as_str().unwrap())
        .join("current")
        .join("site");
    assert_eq!(
        std::fs::read_to_string(dir.join("index.html")).unwrap(),
        "<h1>hello</h1>"
    );

    // A new version replaces the old one.
    let (status, body) = upload(
        &api,
        &who,
        "PUT",
        "/api/v1/sites/landing?filename=a.html",
        b"<h1>v2</h1>",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        std::fs::read_to_string(dir.join("index.html")).unwrap(),
        "<h1>v2</h1>"
    );

    // Things that are not sites are refused, and the live site is untouched.
    for (name, bytes) in [
        ("x.exe", &b"MZ"[..]),
        ("x.zip", b"not a zip"),
        ("x.tar.gz", b"not a tarball"),
        ("x.html", b""),
    ] {
        let (status, _) = upload(
            &api,
            &who,
            "PUT",
            &format!("/api/v1/sites/landing?filename={name}"),
            bytes,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("index.html")).unwrap(),
        "<h1>v2</h1>"
    );

    // An ordinary app is not a site.
    let (status, _) = aegis_web_create_app(&api, &who).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = upload(
        &api,
        &who,
        "PUT",
        "/api/v1/sites/plain?filename=a.html",
        b"x",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

async fn aegis_web_create_app(api: &Api, who: &(String, String)) -> (StatusCode, Value) {
    let res = aegis_web::router(api.state.clone())
        .oneshot(
            Request::post("/api/v1/projects")
                .header("host", "127.0.0.1:8420")
                .header("cookie", &who.0)
                .header("x-csrf-token", &who.1)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "plain", "repository_url": "https://github.com/acme/plain.git"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
