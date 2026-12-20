//! One dashboard for several servers: a hub reaches another Aegis with a hub key.
#![cfg(unix)]

mod common;

use aegis_auth::TokenScope;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const PW: &str = "a-long-enough-password";

struct User {
    cookie: String,
    csrf: String,
}

async fn send(api: &Api, req: Request<Body>) -> (StatusCode, String, Value) {
    let res = aegis_web::router(api.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = res.status();
    let cookie = res
        .headers()
        .get("set-cookie")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        cookie,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn login(api: &Api, username: &str, password: &str) -> User {
    let (status, cookie, body) = send(
        api,
        Request::post("/api/v1/auth/login")
            .header("host", "127.0.0.1:8420")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"username": username, "password": password}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    User {
        cookie: cookie.split(';').next().unwrap().to_string(),
        csrf: body["csrf_token"].as_str().unwrap().to_string(),
    }
}

impl User {
    async fn call(&self, api: &Api, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:8420")
            .header("cookie", &self.cookie)
            .header("x-csrf-token", &self.csrf);
        let body = if method == "GET" {
            Body::empty()
        } else {
            req = req.header("content-type", "application/json");
            Body::from(body.to_string())
        };
        let (status, _, value) = send(api, req.body(body).unwrap()).await;
        (status, value)
    }
}

/// The id of the first server besides this one.
async fn list_id(admin: &User, hub: &Api) -> String {
    let (_, list) = admin.call(hub, "GET", "/api/v1/servers", json!({})).await;
    list[1]["id"].as_str().unwrap().to_string()
}

/// Serves `node` on a real port and returns its address.
async fn serve_node(node: &Api) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = node.state.clone();
    tokio::spawn(async move {
        let _ = aegis_web::serve(listener, state, std::future::pending()).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn a_hub_manages_another_server() {
    let node = api().await;
    let url = serve_node(&node).await;
    let key = node
        .state
        .auth
        .create_token("hub", TokenScope::Hub)
        .await
        .unwrap()
        .token;

    let hub = api().await;
    let admin = login(&hub, "admin", ADMIN_PASSWORD).await;

    // A wrong key is refused and nothing is stored.
    let (status, body) = admin
        .call(
            &hub,
            "POST",
            "/api/v1/servers",
            json!({"name": "vps2", "url": url, "key": "aegis_wrong"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");

    // An address nobody listens on is reported as unreachable.
    let (status, body) = admin
        .call(
            &hub,
            "POST",
            "/api/v1/servers",
            json!({"name": "gone", "url": "http://127.0.0.1:9", "key": key}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["error"]["code"], "server_unreachable");

    let (status, body) = admin
        .call(
            &hub,
            "POST",
            "/api/v1/servers",
            json!({"name": "vps2", "url": url, "key": key}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["status"], "online");

    // The list shows this server first, then vps2, with live status.
    let (status, list) = admin.call(&hub, "GET", "/api/v1/servers", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list[0]["id"], "local");
    assert_eq!(list[1]["name"], "vps2");
    assert_eq!(list[1]["status"], "online");

    // Requests for it go through the hub and arrive as the hub's user.
    let (status, body) = admin
        .call(&hub, "GET", "/api/v1/servers/vps2/auth/session", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "admin@hub");
    assert_eq!(body["role"], "admin");
    let (status, body) = admin
        .call(&hub, "GET", "/api/v1/servers/vps2/projects", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));

    // The server's own owner-only features stay closed to the hub.
    let (status, _) = admin
        .call(&hub, "GET", "/api/v1/servers/vps2/system/server", json!({}))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // And a hub cannot chain to another hub.
    let (status, _) = admin
        .call(&hub, "GET", "/api/v1/servers/vps2/servers", json!({}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The hub's roles apply: a viewer can read but not change.
    for (name, role) in [("vic", "viewer"), ("dee", "deployer")] {
        let (status, body) = admin
            .call(
                &hub,
                "POST",
                "/api/v1/users",
                json!({"username": name, "password": PW, "role": role}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let server_id = list_id(&admin, &hub).await;
    let (status, body) = admin
        .call(
            &hub,
            "PUT",
            "/api/v1/users/vic/servers",
            json!({"grants": [{"server": server_id, "role": "viewer"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let vic = login(&hub, "vic", PW).await;
    let (status, _) = vic
        .call(&hub, "GET", "/api/v1/servers/vps2/projects", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = vic
        .call(
            &hub,
            "POST",
            "/api/v1/servers/vps2/processes/x/start",
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Adding servers is for the owner.
    let (status, _) = vic
        .call(
            &hub,
            "POST",
            "/api/v1/servers",
            json!({"name": "x", "url": "http://127.0.0.1:9", "key": "k"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // An API token never reaches other servers.
    let (status, _) = hub.get("/api/v1/servers/vps2/projects").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = hub.get("/api/v1/servers").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Without a grant a non-admin gets nothing on the other server, and sees it nowhere.
    let dee = login(&hub, "dee", PW).await;
    let (status, _) = dee
        .call(&hub, "GET", "/api/v1/servers/vps2/projects", json!({}))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, list) = dee.call(&hub, "GET", "/api/v1/servers", json!({})).await;
    assert_eq!(list.as_array().unwrap().len(), 1);

    // Grant dee the deployer role on vps2, for one of its two apps.
    let mut ids = Vec::new();
    for name in ["shop", "blog"] {
        let id = node
            .state
            .control
            .register_project(aegis_control::RegisterProject {
                name: name.into(),
                repository_url: format!("https://github.com/acme/{name}.git"),
                ..Default::default()
            })
            .await
            .unwrap()
            .id;
        ids.push(id.to_string());
    }
    let (status, body) = admin
        .call(
            &hub,
            "PUT",
            "/api/v1/users/dee/servers",
            json!({"grants": [{"server": server_id, "role": "deployer", "apps": [ids[0]]}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = dee
        .call(&hub, "GET", "/api/v1/servers/vps2/projects", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["shop"], "only the granted app is visible");
    // The other app does not exist as far as dee can tell.
    let (status, _) = dee
        .call(&hub, "GET", "/api/v1/servers/vps2/projects/blog", json!({}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The role is the grant's: a deployer may not change settings there.
    let (status, _) = dee
        .call(
            &hub,
            "PUT",
            "/api/v1/servers/vps2/projects/shop/hide",
            json!({"password": "x"}),
        )
        .await;
    assert_ne!(status, StatusCode::OK);
    let (_, list) = dee.call(&hub, "GET", "/api/v1/servers", json!({})).await;
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert!(list[1]["url"].is_null(), "addresses are for admins");

    // Removing the server stops the proxy; the server itself is untouched.
    let (status, _) = admin
        .call(&hub, "DELETE", "/api/v1/servers/vps2", json!({}))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = admin
        .call(&hub, "GET", "/api/v1/servers/vps2/projects", json!({}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_hub_key_must_name_the_user_and_only_the_owner_makes_one() {
    let node = api().await;
    let url = serve_node(&node).await;
    let key = node
        .state
        .auth
        .create_token("hub", TokenScope::Hub)
        .await
        .unwrap()
        .token;
    // Without the headers naming who acts, the key does nothing.
    let res = reqwest_like_get(&url, &key).await;
    assert_eq!(res, StatusCode::BAD_REQUEST);

    // Another admin cannot hand out hub keys; the owner can.
    let admin = login(&node, "admin", ADMIN_PASSWORD).await;
    let (status, _) = admin
        .call(
            &node,
            "POST",
            "/api/v1/users",
            json!({"username": "ada", "password": PW, "role": "admin"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let ada = login(&node, "ada", PW).await;
    let (status, _) = ada
        .call(
            &node,
            "POST",
            "/api/v1/tokens",
            json!({"name": "hub2", "scope": "hub"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = admin
        .call(
            &node,
            "POST",
            "/api/v1/tokens",
            json!({"name": "hub2", "scope": "hub"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
}

/// GET /api/v1/projects with only the bearer key, over a real connection.
async fn reqwest_like_get(url: &str, key: &str) -> StatusCode {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = url.trim_start_matches("http://");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /api/v1/projects HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).await.unwrap();
    let code: u16 = buf.split_whitespace().nth(1).unwrap().parse().unwrap();
    StatusCode::from_u16(code).unwrap()
}
