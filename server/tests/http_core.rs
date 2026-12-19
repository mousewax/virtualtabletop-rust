use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use flate2::read::GzDecoder;
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use vtt_server::app::AppState;
use vtt_server::config::Config;
use vtt_server::create_app;

static BOOTSTRAP_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn repo_root() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
}

fn build_test_app() -> (axum::Router, tempfile::TempDir, u64) {
    let temp = tempfile::tempdir().expect("tempdir");
    // Isolate runtime save/assets directory and serialize first-start config bootstrap across tests.
    let config = {
        let _guard = BOOTSTRAP_LOCK.lock().expect("lock");
        Config::load_with_save_dir(repo_root(), Some(0), Some(temp.path().to_path_buf()))
            .expect("load config")
    };
    let state = AppState::initialize(config).expect("init state");
    let server_start = state.server_start;
    let app = create_app(state);
    (app, temp, server_start)
}

async fn read_body_bytes(res: axum::response::Response) -> Vec<u8> {
    res.into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec()
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("gunzip");
    out
}

#[tokio::test]
async fn root_redirects_to_four_char_room_id() {
    let (app, _tmp, _) = build_test_app();
    let res = app
        .oneshot(Request::get("/").body(Body::empty()).expect("req"))
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::FOUND);
    let loc = res
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .expect("location");
    assert_eq!(loc.len(), 4);
    assert!(loc.chars().all(|c| c.is_ascii_alphanumeric()));
}

#[tokio::test]
async fn room_html_serves_gzipped_and_plain_with_client_config() {
    let (app, _tmp, _) = build_test_app();

    let gz_res = app
        .clone()
        .oneshot(
            Request::get("/myroom")
                .header(header::ACCEPT_ENCODING, "gzip, deflate")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(gz_res.status(), StatusCode::OK);
    assert_eq!(
        gz_res.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    assert_eq!(
        gz_res.headers().get(header::VARY).unwrap(),
        "Accept-Encoding"
    );
    let html_bytes = gunzip(&read_body_bytes(gz_res).await);
    let html = String::from_utf8(html_bytes).expect("utf8");
    assert!(html.contains("const config = {"));
    assert!(!html.contains("adminURL"));
    assert!(!html.contains("/*** CSS ***/"));
    assert!(!html.contains("//*** JS ***//"));

    let invalid_res = app
        .oneshot(Request::get("/bad!room").body(Body::empty()).expect("req"))
        .await
        .expect("res");
    assert_eq!(invalid_res.status(), StatusCode::OK);
    let invalid_body = String::from_utf8(read_body_bytes(invalid_res).await).expect("utf8");
    assert_eq!(invalid_body, "Invalid characters in room ID.");
}

#[tokio::test]
async fn edit_js_checks_server_start_header_and_query() {
    let (app, _tmp, server_start) = build_test_app();

    let ok_res = app
        .clone()
        .oneshot(
            Request::get(format!("/edit.js?serverStart={server_start}"))
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(ok_res.status(), StatusCode::OK);
    assert_eq!(
        ok_res.headers().get("x-server-start").unwrap(),
        &server_start.to_string()
    );
    let js = String::from_utf8(gunzip(&read_body_bytes(ok_res).await)).expect("utf8");
    assert!(js.contains("initializeEditMode"));
    assert!(!js.contains("//*** HTML ***//"));
    assert!(!js.contains("//*** CSS ***//"));

    let conflict_res = app
        .oneshot(
            Request::get("/edit.js?serverStart=1")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(conflict_res.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn static_fonts_symbols_and_scripts_endpoints() {
    let (app, _tmp, _) = build_test_app();

    let fonts_res = app
        .clone()
        .oneshot(Request::get("/fonts.css").body(Body::empty()).expect("req"))
        .await
        .expect("res");
    assert_eq!(fonts_res.status(), StatusCode::OK);
    assert_eq!(
        fonts_res.headers().get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=300, must-revalidate"
    );
    assert!(fonts_res.headers().get(header::ETAG).is_some());

    let sym_res = app
        .clone()
        .oneshot(
            Request::get("/i/fonts/symbols.json")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(sym_res.status(), StatusCode::OK);
    assert_eq!(
        sym_res.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    let sym_json: Value = serde_json::from_slice(&gunzip(&read_body_bytes(sym_res).await))
        .expect("parse symbols json");
    assert!(sym_json.is_object() || sym_json.is_array());

    let fflate_res = app
        .clone()
        .oneshot(
            Request::get("/scripts/fflate")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(fflate_res.status(), StatusCode::OK);
    assert_eq!(
        fflate_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/javascript"
    );

    let unknown_script = app
        .oneshot(
            Request::get("/scripts/nope")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(unknown_script.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn assets_and_assetcheck_parity() {
    let (app, tmp, _) = build_test_app();
    let png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
    let asset_name = format!("{}_{}", crc32fast::hash(&png) as i32, png.len());
    fs::create_dir_all(tmp.path().join("assets")).expect("mkdir");
    fs::write(tmp.path().join("assets").join(&asset_name), &png).expect("write asset");

    let get_res = app
        .clone()
        .oneshot(
            Request::get(format!("/assets/{asset_name}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(get_res.status(), StatusCode::OK);
    assert_eq!(
        get_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        get_res.headers().get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=31536000, immutable"
    );
    let asset_etag = get_res
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(read_body_bytes(get_res).await, png);

    let asset_304 = app
        .clone()
        .oneshot(
            Request::get(format!("/assets/{asset_name}"))
                .header(header::IF_NONE_MATCH, &asset_etag)
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(asset_304.status(), StatusCode::NOT_MODIFIED);

    let missing_304 = app
        .clone()
        .oneshot(
            Request::get("/assets/999999_1")
                .header(header::IF_NONE_MATCH, "*")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(missing_304.status(), StatusCode::NOT_FOUND);

    let check_res = app
        .oneshot(
            Request::post("/assetcheck")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&vec![
                        asset_name.clone(),
                        "999_1".to_string(),
                        "../bad".to_string(),
                    ])
                    .unwrap(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(check_res.status(), StatusCode::OK);
    let check_json: Value = serde_json::from_slice(&read_body_bytes(check_res).await).unwrap();
    assert_eq!(check_json[&asset_name], Value::Bool(true));
    assert_eq!(check_json["999_1"], Value::Bool(false));
    assert!(check_json.get("../bad").is_none());
}

#[tokio::test]
async fn library_decks_widgets_emoji_and_state_endpoints() {
    let (app, tmp, _) = build_test_app();

    let emoji_res = app
        .clone()
        .oneshot(
            Request::get("/api/emojiVariants")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(emoji_res.status(), StatusCode::OK);
    let emojis: Value = serde_json::from_slice(&read_body_bytes(emoji_res).await).unwrap();
    assert!(emojis.as_array().is_some_and(|a| !a.is_empty()));

    let widgets_res = app
        .clone()
        .oneshot(
            Request::get("/api/widgets")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(widgets_res.status(), StatusCode::OK);
    let widgets: Value = serde_json::from_slice(&read_body_bytes(widgets_res).await).unwrap();
    assert!(widgets.get("widgets").is_some());

    let decks_res = app
        .clone()
        .oneshot(
            Request::get("/api/library/decks")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(decks_res.status(), StatusCode::OK);
    let decks: Vec<Value> = serde_json::from_slice(&read_body_bytes(decks_res).await).unwrap();
    assert!(!decks.is_empty(), "expected at least one library deck");

    let first = &decks[0];
    let encode = |s: &str| {
        let mut out = String::new();
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    };
    let deck_url = format!(
        "/api/library/decks/{}/{}/{}/{}",
        encode(first["library"].as_str().unwrap()),
        encode(first["game"].as_str().unwrap()),
        encode(first["file"].as_str().unwrap()),
        encode(first["deck"].as_str().unwrap()),
    );
    let deck_res = app
        .clone()
        .oneshot(Request::get(&deck_url).body(Body::empty()).expect("req"))
        .await
        .expect("res");
    assert_eq!(deck_res.status(), StatusCode::OK);
    let deck_body: Value = serde_json::from_slice(&read_body_bytes(deck_res).await).unwrap();
    assert!(deck_body["deck"].get("id").is_none());
    assert!(deck_body["cards"].as_array().is_some_and(|c| !c.is_empty()));

    // Write a room file and verify /state/{room} vs /state/{room}/false.
    fs::create_dir_all(tmp.path().join("rooms")).expect("mkdir rooms");
    fs::write(
        tmp.path().join("rooms/testroom.json"),
        r#"{"_meta":{"version":24,"gameSettings":{"legacyModes":{}},"states":{"s1":{}}},"w1":{"id":"w1"}}"#,
    )
    .expect("write room");

    let state_meta = app
        .clone()
        .oneshot(
            Request::get("/state/testroom")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(state_meta.status(), StatusCode::OK);
    assert_eq!(
        state_meta
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "*"
    );
    let state_json: Value = serde_json::from_slice(&read_body_bytes(state_meta).await).unwrap();
    assert_eq!(state_json["_meta"]["version"], 24);
    assert!(state_json["_meta"].get("states").is_none());
    assert_eq!(state_json["w1"]["id"], "w1");

    let state_no_meta = app
        .oneshot(
            Request::get("/state/testroom/false")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(state_no_meta.status(), StatusCode::OK);
    let no_meta_json: Value =
        serde_json::from_slice(&read_body_bytes(state_no_meta).await).unwrap();
    assert!(no_meta_json.get("_meta").is_none());
    assert_eq!(no_meta_json["w1"]["id"], "w1");
}

#[tokio::test]
async fn phase_a_brotli_etag_304_and_binary_skip() {
    let (app, _tmp, server_start) = build_test_app();

    // room.html serves Brotli and honors ETag/304.
    let br_room = app
        .clone()
        .oneshot(
            Request::get("/myroom")
                .header(header::ACCEPT_ENCODING, "gzip, br")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(br_room.status(), StatusCode::OK);
    assert_eq!(
        br_room.headers().get(header::CONTENT_ENCODING).unwrap(),
        "br"
    );
    let room_etag = br_room
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        br_room.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-cache"
    );
    let room_304 = app
        .clone()
        .oneshot(
            Request::get("/myroom")
                .header(header::ACCEPT_ENCODING, "br")
                .header(header::IF_NONE_MATCH, &room_etag)
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(room_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(room_304.headers().get(header::ETAG).unwrap(), &room_etag);

    // edit.js checks serverStart 409 BEFORE If-None-Match 304, and preserves x-server-start on 304.
    let edit_ok = app
        .clone()
        .oneshot(
            Request::get(format!("/edit.js?serverStart={server_start}"))
                .header(header::ACCEPT_ENCODING, "br")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(edit_ok.status(), StatusCode::OK);
    assert_eq!(
        edit_ok.headers().get(header::CONTENT_ENCODING).unwrap(),
        "br"
    );
    let edit_etag = edit_ok
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let edit_304 = app
        .clone()
        .oneshot(
            Request::get(format!("/edit.js?serverStart={server_start}"))
                .header(header::IF_NONE_MATCH, &edit_etag)
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(edit_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        edit_304.headers().get("x-server-start").unwrap(),
        &server_start.to_string()
    );
    let edit_409 = app
        .clone()
        .oneshot(
            Request::get("/edit.js?serverStart=1")
                .header(header::IF_NONE_MATCH, &edit_etag)
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(edit_409.status(), StatusCode::CONFLICT);

    // /api/library/decks is dynamically compressed via CompressionLayer and supports 304.
    let decks_gz = app
        .clone()
        .oneshot(
            Request::get("/api/library/decks")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(decks_gz.status(), StatusCode::OK);
    assert_eq!(
        decks_gz.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    let decks_etag = decks_gz
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let decks_bytes = gunzip(&read_body_bytes(decks_gz).await);
    let decks_json: Vec<Value> = serde_json::from_slice(&decks_bytes).expect("parse decks");
    assert!(!decks_json.is_empty());

    let decks_304 = app
        .clone()
        .oneshot(
            Request::get("/api/library/decks")
                .header(header::IF_NONE_MATCH, &decks_etag)
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(decks_304.status(), StatusCode::NOT_MODIFIED);

    // Static binary file under /i/ gets Cache-Control and is NOT compressed.
    let png_res = app
        .oneshot(
            Request::get("/i/branding/android-512.png")
                .header(header::ACCEPT_ENCODING, "br, gzip")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(png_res.status(), StatusCode::OK);
    assert!(png_res.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(
        png_res.headers().get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=300, must-revalidate"
    );
}
