use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use vtt_server::app::AppState;
use vtt_server::config::Config;
use vtt_server::create_app;
use vtt_server::zip_util;

static BOOTSTRAP_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn repo_root() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
}

fn build_app() -> (axum::Router, Arc<AppState>, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config = {
        let _g = BOOTSTRAP_LOCK.lock().expect("lock");
        Config::load_with_save_dir(repo_root(), Some(0), Some(tmp.path().to_path_buf()))
            .expect("config")
    };
    let state = AppState::initialize(config).expect("state");
    let router = create_app(state.clone());
    (router, state, tmp)
}

async fn body_bytes(res: axum::response::Response) -> Vec<u8> {
    res.into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes()
        .to_vec()
}

fn make_vtt_zip(asset_bytes: &[u8]) -> (Vec<u8>, String) {
    let asset_name = format!(
        "{}_{}",
        crc32fast::hash(asset_bytes) as i32,
        asset_bytes.len()
    );
    let state = json!({
        "_meta": { "version": 24, "info": { "name": "Fixture Game", "players": "2-4" } },
        "card1": { "id": "card1", "image": format!("/assets/{asset_name}") }
    });
    let zip = zip_util::create_zip(
        vec![
            ("0.json".to_string(), serde_json::to_vec(&state).unwrap()),
            (format!("assets/{asset_name}"), asset_bytes.to_vec()),
        ],
        true,
    )
    .expect("create vtt zip");
    (zip, asset_name)
}

#[tokio::test]
async fn asset_upload_deduplication_and_retrieval() {
    let (app, _state, tmp) = build_app();
    let png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
    let expected = format!("/assets/{}_{}", crc32fast::hash(&png) as i32, png.len());

    let res1 = app
        .clone()
        .oneshot(
            Request::put("/asset")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(png.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res1.status(), StatusCode::OK);
    assert_eq!(String::from_utf8(body_bytes(res1).await).unwrap(), expected);

    // Re-upload identical bytes -> identical path, single file on disk.
    let res2 = app
        .clone()
        .oneshot(
            Request::put("/asset")
                .body(Body::from(png.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body_bytes(res2).await).unwrap(), expected);
    assert_eq!(fs::read_dir(tmp.path().join("assets")).unwrap().count(), 1);

    let get_res = app
        .oneshot(Request::get(&expected).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(get_res.status(), StatusCode::OK);
    assert_eq!(
        get_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(body_bytes(get_res).await, png);
}

#[tokio::test]
async fn vtt_add_download_share_and_move_server_roundtrip() {
    let (app, _state, tmp) = build_app();
    let png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 9, 8, 7, 6];
    let (vtt_zip, asset_name) = make_vtt_zip(&png);

    // Upload .vtt archive via /addState.
    let add_res = app
        .clone()
        .oneshot(
            Request::put("/addState/archroom/g1/file/fixture.vtt")
                .body(Body::from(vtt_zip.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(add_res.status(), StatusCode::OK);
    assert_eq!(String::from_utf8(body_bytes(add_res).await).unwrap(), "OK");
    assert!(tmp.path().join("assets").join(&asset_name).exists());

    // Download single .vtt archive and verify contents.
    let dl_res = app
        .clone()
        .oneshot(Request::get("/dl/archroom/g1").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(dl_res.status(), StatusCode::OK);
    assert_eq!(
        dl_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );
    assert!(dl_res
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("Fixture_Game.vtt"));
    let dl_zip = body_bytes(dl_res).await;
    let listed = zip_util::list_entries(&dl_zip).unwrap();
    assert!(listed.contains_key("0.json"));
    assert!(listed.contains_key(&format!("assets/{asset_name}")));

    // Download full room .vttc collection.
    let vttc_res = app
        .clone()
        .oneshot(Request::get("/dl/archroom").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(vttc_res.status(), StatusCode::OK);
    let vttc_listed = zip_util::list_entries(&body_bytes(vttc_res).await).unwrap();
    assert!(vttc_listed.contains_key("Fixture Game.vtt"));

    // Create share link and download via /s/{id}/name.vtt.
    let share_res = app
        .clone()
        .oneshot(
            Request::get("/share/archroom/g1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(share_res.status(), StatusCode::OK);
    let share_url = String::from_utf8(body_bytes(share_res).await).unwrap();
    assert!(share_url.starts_with("/game/"));
    let share_id = share_url.strip_prefix("/game/").unwrap();

    let s_dl = app
        .clone()
        .oneshot(
            Request::get(format!("/s/{share_id}/download.vtt"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(s_dl.status(), StatusCode::OK);
    assert_eq!(
        s_dl.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );

    // /api/shareDetails returns metadata + emptyRoomID.
    let details_res = app
        .clone()
        .oneshot(
            Request::get(format!("/api/shareDetails/{share_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let details: Value = serde_json::from_slice(&body_bytes(details_res).await).unwrap();
    assert_eq!(details["name"], "Fixture Game");
    assert!(details["emptyRoomID"]
        .as_str()
        .is_some_and(|s| s.len() == 4));

    // /moveServer transfers archive into another room.
    let move_res = app
        .clone()
        .oneshot(
            Request::put("/moveServer/movedroom/http%3A%2F%2Fexample.com/true")
                .body(Body::from(vtt_zip))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(move_res.status(), StatusCode::OK);
    let moved_state_res = app
        .oneshot(
            Request::get("/state/movedroom")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let moved_state: Value = serde_json::from_slice(&body_bytes(moved_state_res).await).unwrap();
    assert_eq!(moved_state["card1"]["id"], "card1");
}

#[tokio::test]
async fn pcio_import_temp_state_and_save_current_state() {
    let (app, _state, tmp) = build_app();
    let widgets = json!([
        { "id": "hand", "type": "hand", "x": 0, "y": 800 },
        { "id": "c1", "type": "counter", "counterValue": 5, "x": 100, "y": 100 },
        { "id": "p1", "type": "gamePiece", "pieceType": "classic", "color": "red", "x": 10, "y": 20 }
    ]);
    let asset_data = b"GIF89a\x01\x00\x01\x00";
    let pcio = zip_util::create_zip(
        vec![
            (
                "widgets.json".to_string(),
                serde_json::to_vec(&widgets).unwrap(),
            ),
            ("schemaVersion".to_string(), b"8".to_vec()),
            ("userassets/tok.gif".to_string(), asset_data.to_vec()),
        ],
        true,
    )
    .unwrap();

    let tmp_res = app
        .clone()
        .oneshot(
            Request::put("/createTempState/pcioroom/abcd1234")
                .body(Body::from(pcio))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tmp_res.status(), StatusCode::OK);
    assert_eq!(
        String::from_utf8(body_bytes(tmp_res).await).unwrap(),
        "abcd1234"
    );
    let temp_file = tmp
        .path()
        .join("states/pcioroom--TEMPSTATE--abcd1234--0.json");
    assert!(temp_file.exists());
    let imported: Value = serde_json::from_slice(&fs::read(temp_file).unwrap()).unwrap();
    assert_eq!(imported["hand"]["type"], "holder");
    assert_eq!(imported["c1"]["text"], 5);
    assert_eq!(imported["p1"]["classes"], "classicPiece");

    // Save current state as a new game and quickSave.
    let save_res = app
        .oneshot(
            Request::get("/saveCurrentState/pcioroom/addState/MySave")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save_res.status(), StatusCode::OK);
    assert_eq!(String::from_utf8(body_bytes(save_res).await).unwrap(), "OK");
}

#[tokio::test]
async fn utility_endpoints_security_guards_and_rate_limit() {
    let (app, _state, tmp) = build_app();

    // PUT /api/widgets blocked when allowPublicLibraryEdits is false.
    let w_res = app
        .clone()
        .oneshot(
            Request::put("/api/widgets")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"widgets":[],"groups":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(w_res.status(), StatusCode::FORBIDDEN);

    // POST /api/decksFromLink rejects non-TTS links (SSRF guard).
    let ssrf_res = app
        .clone()
        .oneshot(
            Request::post("/api/decksFromLink")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"link":"http://127.0.0.1:80/secret"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ssrf_res.status(), StatusCode::BAD_REQUEST);

    // POST /heapsnapshot explicitly reports 501.
    let heap_res = app
        .clone()
        .oneshot(Request::post("/heapsnapshot").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(heap_res.status(), StatusCode::NOT_IMPLEMENTED);

    // PUT /clientError saves crash report and rate-limits feedback.
    let fb1 = app
        .clone()
        .oneshot(
            Request::put("/clientError")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"type":"feedback","message":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fb1.status(), StatusCode::OK);
    let err_id = String::from_utf8(body_bytes(fb1).await).unwrap();
    assert_eq!(err_id.len(), 8);
    assert!(tmp
        .path()
        .join("errors")
        .join(format!("{err_id}.json"))
        .exists());

    let fb2 = app
        .oneshot(
            Request::put("/clientError")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"type":"feedback","message":"spam"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8(body_bytes(fb2).await).unwrap(),
        "Please wait a few seconds before sending more feedback."
    );
}
