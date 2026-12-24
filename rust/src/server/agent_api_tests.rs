// BT-006 FR-11 item 23. Exercise both surfaces over the same HTTP server.
use super::*;

const AUTH: &str = "Authorization: Bearer t\r\n";

fn ok((status, body): (u16, String)) -> Value {
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn api_gate_precedes_dispatch_and_body_parsing() {
    let off = test_server(false, true).await;
    let starting = test_server(true, false).await;
    let cookie = format!(
        "Cookie: {}={}\r\nOrigin: http://{}\r\n",
        crate::gate::cookie_name(0), crate::gate::cookie_value("t"), starting.addr
    );
    assert_eq!(starting.status("POST", "/groups", &cookie, "{}").await, 503);
    assert_eq!(off.get("/groups").await.0, 200);
    for (method, path) in [
        ("GET", "/api/sessions"), ("POST", "/api/sessions"), ("POST", "/api/exec"),
        ("GET", "/api/commands"), ("GET", "/api/transcript"),
        ("POST", "/api/sessions/x/lock"), ("DELETE", "/api/sessions/x/lock"),
        ("GET", "/api/groups"), ("POST", "/api/groups"), ("PATCH", "/api/groups/x"),
        ("DELETE", "/api/groups/x"), ("POST", "/api/groups/x/move"), ("POST", "/api/groups/x/ungroup"),
        ("PATCH", "/api/sessions/x"), ("POST", "/api/sessions/x/move"), ("POST", "/api/sessions/x/close"),
        ("GET", "/api/past-sessions"), ("GET", "/api/past-sessions/x/preview"),
        ("POST", "/api/past-sessions/x/reopen"), ("GET", "/api/profiles"), ("GET", "/api/sessions/x/history.txt"),
    ] {
        let legacy = method == "POST" && matches!(path, "/api/sessions" | "/api/exec");
        let body = if legacy { "{}" } else { "{" };
        assert_eq!(off.status(method, path, AUTH, body).await, 404, "{method} {path}");
        assert_eq!(off.status(method, path, "", body).await, 404, "{method} {path}");
        for header in ["", &cookie, "Authorization: Bearer wrong\r\n"] {
            assert_eq!(starting.status(method, path, header, body).await, 401, "{method} {path}");
        }
        assert_eq!(starting.status(method, path, AUTH, body).await, 503, "{method} {path}");
        let query = format!("{path}?token=t");
        assert_eq!(starting.status(method, &query, "", body).await, if legacy { 401 } else { 503 }, "{method} {path}");
        let with_token = r#"{"token":"t"}"#;
        assert_eq!(starting.status(method, path, "", with_token).await, if legacy { 503 } else { 401 }, "{method} {path}");
        if legacy {
            assert_eq!(off.status(method, path, "", "{").await, 400);
            assert_eq!(off.status(method, path, "", "null").await, 500);
        }
    }
}

#[tokio::test]
async fn ui_only_operations_have_no_agent_alias() {
    let s = test_server(true, true).await;
    let session = ok(s.post("/api/sessions", "{}").await);
    let id = session["id"].as_str().unwrap();
    let group = ok(s.post("/groups", "{}").await);
    let g = group["id"].as_str().unwrap();
    for (method, path) in [
        ("DELETE", "/sessions/ID"), ("POST", "/sessions/ID/active"), ("POST", "/sessions/ID/takeover"),
        ("GET", "/sessions/ID/history?before=0"), ("POST", "/sessions/ID/upload-check"),
        ("GET", "/groups/GID/delete-preview"), ("POST", "/groups/GID/close"),
        ("GET", "/profiles/manage"), ("POST", "/profiles"), ("POST", "/profiles/reveal"),
        ("POST", "/profiles/delete"), ("POST", "/profiles/start"), ("POST", "/profiles/restart"),
        ("DELETE", "/past-sessions/ID"), ("POST", "/update/apply"), ("GET", "/version"),
        ("POST", "/groups/GID/extra/move"), ("GET", "/sessions/ID/extra/history.txt"),
    ] {
        let path = format!("/api{}", path.replace("GID", g).replace("ID", id));
        assert_eq!(s.status(method, &path, AUTH, "{}").await, 404, "{method} {path}");
    }
    assert_eq!(s.get("/sessions").await, s.get("/api/sessions").await);
    assert_eq!(ok(s.get("/sessions").await)[0]["id"], id);
}

#[tokio::test]
async fn groups_and_tabs_share_the_ui_order_and_refusals() {
    let s = test_server(true, true).await;
    let first = ok(s.post("/api/sessions", "{}").await);
    assert_eq!(first["group"], "default");
    let a = first["id"].as_str().unwrap();
    let group = ok(s.request("POST", "/api/groups?token=t", "", r#"{"name":"work"}"#).await);
    let g = group["id"].as_str().unwrap();
    assert_eq!(group["sessions"], json!([]));
    let path = format!("/api/groups/{g}");
    let edit = r#"{"name":"build","color":"red","collapsed":true}"#;
    let changed = ok(s.request("PATCH", &path, AUTH, edit).await);
    assert_eq!(changed["name"], "build");
    assert_eq!(changed["collapsed"], true);
    assert_eq!(ok(s.get("/groups").await)[1], changed);
    let b = ok(s.post("/api/sessions", &json!({"group":g}).to_string()).await);
    assert_eq!(b["group"], g);
    let b = b["id"].as_str().unwrap();
    let groups = s.get("/groups").await;
    assert_eq!(s.get("/api/groups").await, groups);
    let tabs = s.get("/sessions").await;
    assert_eq!(s.get("/api/sessions").await, tabs);
    assert_eq!(ok(tabs.clone())[1]["group"], g);
    for (method, route, body, status) in [
        ("POST", "/api/groups", r#"{"sessions":[7]}"#, 400),
        ("POST", "/api/groups", r#"{"sessions":["missing"]}"#, 404),
        ("PATCH", "/api/groups/missing", "{}", 404),
        ("DELETE", "/api/groups/missing", "", 404),
        ("POST", "/api/groups/missing/ungroup", "", 404),
        ("POST", "/api/groups/missing/move", "{}", 404),
        ("POST", "/api/groups/default/move", r#"{"before_group":"gone"}"#, 409),
        ("POST", "/api/sessions/missing/move", "{}", 404),
        ("PATCH", "/api/sessions/missing", "{}", 404),
        ("POST", "/api/sessions/ID/move", r#"{"group":"gone"}"#, 404),
        ("POST", "/api/sessions/ID/move", r#"{"before":"gone"}"#, 409),
    ] {
        assert_eq!(s.status(method, &route.replace("ID", a), AUTH, body).await, status, "{method} {route}");
    }
    for (method, route) in [("DELETE", "/api/groups/default"), ("POST", "/api/groups/default/ungroup")] {
        assert_eq!(s.request(method, route, AUTH, "").await, (409, r#"{"code":"default_group"}"#.into()));
    }
    assert_eq!(s.request("DELETE", &path, AUTH, "").await,
        (409, r#"{"code":"confirmation_required","count":1}"#.into()));
    assert_eq!(s.get("/groups").await, groups);
    assert_eq!(s.get("/sessions").await, tabs);
    let moved = s.post(&format!("{path}/move"), r#"{"before_group":"default"}"#).await;
    assert_eq!(moved, s.get("/sessions").await);
    assert_eq!(ok(moved)[0]["id"], b);
    let old = s.post("/api/groups/default/move", &json!({"before":b}).to_string()).await;
    assert_eq!(ok(old)[0]["id"], a);
    let move_a = format!("/api/sessions/{a}/move");
    ok(s.post(&format!("/sessions/{a}/active"), "").await);
    assert_eq!(ok(s.get("/api/groups").await)[0]["last_active"], a);
    let moved = s.post(&move_a, &json!({"before":b}).to_string()).await;
    assert_eq!(moved, s.get("/sessions").await);
    assert_eq!(ok(moved)[0]["group"], g);
    let list = ok(s.get("/api/groups").await);
    assert_eq!(list[0]["last_active"], Value::Null);
    assert_eq!(list[1]["last_active"], Value::Null);
    assert_eq!(ok(s.post(&move_a, r#"{"group":null}"#).await)[0]["group"], "default");
    ok(s.post(&move_a, &json!({"group":g}).to_string()).await);
    assert_eq!(ok(s.post(&format!("{path}/ungroup"), "").await), json!({"ok":true}));
    let list = ok(s.get("/api/groups").await);
    assert_eq!(list[0]["sessions"], json!([b,a]));
    let empty = ok(s.post("/api/groups", "{}").await);
    let delete = format!("/api/groups/{}", empty["id"].as_str().unwrap());
    assert_eq!(ok(s.request("DELETE", &delete, AUTH, "").await), json!({"ok":true}));
    assert_eq!(ok(s.get("/groups").await), list);
}

const FORCE: &str = r#"{"close_running":true}"#;

#[tokio::test]
async fn single_close_validates_the_request_before_looking_up_the_tab() {
    let s = test_server(true, true).await;
    let seat = ok(s.post("/api/sessions", "{}").await);
    let id = seat["id"].as_str().unwrap();
    let close = format!("/api/sessions/{id}/close");
    for (suffix, body) in [
        ("", "{"), ("", "null"), ("", "[]"), ("", "[true]"), ("", r#"{"force":true}"#),
        ("", r#"{"close_running":false,"close_running":true}"#),
        ("", r#"{"close_running":true,"close_running":false}"#),
        ("", r#"{"close_running":null}"#), ("", r#"{"close_running":"true"}"#),
        ("", r#"{"close_running":1}"#), ("", r#"{"close_running":true,"extra":1}"#),
        ("?unless=running", FORCE), ("?unless=typo", ""), ("?unless=", ""),
        ("?unless=running&unless=running", ""), ("?unless=running&%75nless=other", FORCE),
    ] {
        for path in [&close[..], "/api/sessions/missing/close"] {
            assert_eq!(s.post(&format!("{path}{suffix}"), body).await.0, 400, "{path}{suffix} {body}");
        }
    }
    assert_eq!(s.post("/api/sessions/missing/close", FORCE).await.0, 404);
    assert_eq!(s.post(&close, FORCE).await, (409, r#"{"code":"locked"}"#.into()));
    assert_eq!(ok(s.get("/sessions").await), json!([seat]));
    ok(s.post(&format!("{close}?unless=running"), r#"{"close_running":false}"#).await);
    assert_eq!(ok(s.get("/api/past-sessions").await)["sessions"], json!([]));
    assert_eq!(s.post(&format!("/api/past-sessions/{id}/reopen"), "").await.0, 404);
}

#[tokio::test]
async fn locks_follow_the_tab_through_close_and_reopen() {
    let s = test_server(true, true).await;
    let seat = ok(s.post("/api/sessions", "{}").await);
    let id = seat["id"].as_str().unwrap();
    let tab = format!("/api/sessions/{id}");
    let lock = format!("{tab}/lock");
    let close = format!("{tab}/close");
    let owner = r#"{"owner":"line"}"#;
    let issued = ok(s.post(&lock, owner).await);
    let key = issued["key"].as_str().unwrap();
    let header = format!("{AUTH}X-BT-Operation-Key: {key}\r\n");
    let edit = r#"{"name":"other","subtitle":"new","pinned":true}"#;
    for head in [AUTH, "Authorization: t\r\nX-BT-Operation-Key: stale\r\n"] {
        for body in ["", FORCE] {
            assert_eq!(s.request("POST", &close, head, body).await, (409, r#"{"code":"locked"}"#.into()));
        }
        assert_eq!(s.status("PATCH", &tab, head, edit).await, 409);
        assert_eq!(s.status("PATCH", &tab, head, r#"{"subtitle":"new"}"#).await, 409);
    }
    let before = ok(s.get("/sessions").await);
    assert_eq!(before[0]["pinned"], false);
    assert_eq!(before[0]["user_name"], Value::Null);
    let marks = ok(s.request("PATCH", &tab, AUTH, r#"{"pinned":true,"color":"red"}"#).await);
    assert_eq!(marks["color"], "red");
    assert_eq!(marks["pinned"], true);
    let group = ok(s.post("/api/groups", "{}").await);
    let moved = ok(s.post(&format!("{tab}/move"), &json!({"group":group["id"]}).to_string()).await);
    assert_eq!(moved[0]["group"], group["id"]);
    let edited = ok(s.request("PATCH", &tab, &header, edit).await);
    assert_eq!(edited["user_name"], "other");
    assert_eq!(edited["subtitle"], "new");
    ok(s.request("POST", &close, &header, FORCE).await);
    let past = format!("/past-sessions/{id}");
    let reopen = format!("/api{past}/reopen");
    assert_eq!(s.get("/api/past-sessions").await, s.get("/past-sessions").await);
    assert_eq!(ok(s.get("/api/past-sessions").await)["sessions"][0]["lock"]["owner"], "line");
    assert_eq!(s.status("DELETE", &format!("/api{past}"), AUTH, "").await, 404);
    assert_eq!(s.post(&reopen, "").await.0, 409);
    let new = ok(s.request("POST", &reopen, &header, "").await);
    assert_ne!(new["id"], id);
    assert_eq!(new["assignment"], 0);
    assert_eq!(new["group"], "default");
    assert_eq!(new["lock"]["revision"], issued["revision"]);
    assert_eq!(s.post(&reopen, "").await.0, 404);
    let tab = format!("/api/sessions/{}", new["id"].as_str().unwrap());
    ok(s.request("DELETE", &format!("{tab}/lock"), &header, "").await);
    assert_eq!(s.status("PATCH", &tab, &header, edit).await, 409);
    assert_eq!(s.status("POST", &format!("{tab}/close"), &header, FORCE).await, 409);
    let next = ok(s.post(&format!("{tab}/lock"), owner).await);
    assert_ne!(next["key"], key);
    assert_eq!(s.status("POST", &format!("{tab}/close"), &header, FORCE).await, 409);
    let current = format!("{AUTH}X-BT-Operation-Key: {}\r\n", next["key"].as_str().unwrap());
    ok(s.request("POST", &format!("{tab}/close"), &current, "").await);
}

#[tokio::test]
async fn history_and_past_preview_keep_their_ui_wire_format() {
    let s = test_server(true, true).await;
    let seat = ok(s.post("/api/sessions", "{}").await);
    let id = seat["id"].as_str().unwrap();
    let tab = format!("/sessions/{id}");
    ok(s.post(&format!("/api{tab}/lock"), r#"{"owner":"line"}"#).await);
    (s.backend.0.lock().unwrap()[0])(PtyEvent::Output(b"first\r\nlast\r\n".to_vec()));
    for suffix in ["", "?tail=6"] {
        let path = format!("{tab}/history.txt{suffix}");
        let (status, headers, body) = s.exchange("GET", &format!("/api{path}"), AUTH, "").await;
        let (_, ui_headers, ui_body) = s.exchange("GET", &path, AUTH, "").await;
        assert_eq!(status, 200);
        assert!(body.contains("last"));
        assert_eq!(body, ui_body);
        assert_eq!(body.contains("first"), suffix.is_empty());
        for field in ["content-type:", "content-disposition:", "x-bt-history-cut:", "cache-control:"] {
            assert_eq!(headers.lines().find(|l| l.starts_with(field)), ui_headers.lines().find(|l| l.starts_with(field)));
        }
    }
    assert_eq!(s.get(&format!("/api{tab}/history.txt?tail=0")).await.0, 400);
    assert_eq!(s.get("/api/sessions/missing/history.txt").await.0, 404);
    let preview = format!("/past-sessions/{id}/preview");
    assert_eq!(s.get(&format!("/api{preview}")).await.0, 404);
    (s.backend.0.lock().unwrap()[0])(PtyEvent::Exited);
    let (status, headers, body) = s.exchange("GET", &format!("/api{preview}"), AUTH, "").await;
    assert!(headers.contains("cache-control: no-store"));
    assert_eq!((status, body.clone()), s.get(&preview).await);
    assert!(ok((status, body))["lines"].as_array().unwrap().contains(&json!("last")));
    assert_eq!(s.get(&format!("/api{tab}/history.txt")).await.0, 404);
}

/// Issue #292: a body that names nothing the route edits — empty, or with a
/// misspelt field — changes nothing. The page's own route keeps its rename.
#[tokio::test]
async fn an_api_edit_that_names_no_field_leaves_the_session_as_it_was() {
    let s = test_server(true, true).await;
    let made = ok(s.post("/api/sessions", r#"{"subtitle":"line A"}"#).await);
    let tab = format!("/api/sessions/{}", made["id"].as_str().unwrap());
    ok(s.request("PATCH", &tab, AUTH, r#"{"name":"build"}"#).await);
    let before = ok(s.get("/api/sessions").await);
    assert_eq!(before[0]["user_name"], "build");
    for body in ["{}", r#"{"nmae":"x"}"#, r#"{"Name":"x","sub_title":null}"#, "[]", "null", "", "{"] {
        assert_eq!(s.status("PATCH", &tab, AUTH, body).await, 400, "{body:?}");
        assert_eq!(ok(s.get("/api/sessions").await), before, "{body:?}");
    }
    // One field it knows is enough, and what is left out stays.
    let edited = ok(s.request("PATCH", &tab, AUTH, r#"{"pinned":true,"nmae":"x"}"#).await);
    assert_eq!((&edited["pinned"], &edited["user_name"], &edited["subtitle"]), (&json!(true), &json!("build"), &json!("line A")));
    let edited = ok(s.request("PATCH", &tab, AUTH, r#"{"subtitle":null}"#).await);
    assert_eq!((&edited["user_name"], &edited["subtitle"]), (&json!("build"), &Value::Null));
    // The name is cleared by saying so.
    assert_eq!(ok(s.request("PATCH", &tab, AUTH, r#"{"name":null}"#).await)["user_name"], Value::Null);
    // The page's route: an empty body is the rename to no name, as before.
    ok(s.request("PATCH", &tab, AUTH, r#"{"name":"again"}"#).await);
    let page = tab.strip_prefix("/api").unwrap();
    assert_eq!(ok(s.request("PATCH", page, AUTH, "{}").await)["user_name"], Value::Null);
}
