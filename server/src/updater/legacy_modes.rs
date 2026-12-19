use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

static VAR_OR_COMPUTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""var |COMPUTE"#).expect("valid var/compute regex"));

pub struct LegacyModeSpec {
    pub name: &'static str,
    pub since: i64,
    pub detect: fn(&Map<String, Value>) -> bool,
}

fn detect_var_or_compute(state: &Map<String, Value>) -> bool {
    let serialized = serde_json::to_string(state).unwrap_or_default();
    VAR_OR_COMPUTE_RE.is_match(&serialized)
}

fn detect_iframe_html_cards(state: &Map<String, Value>) -> bool {
    for widget in state.values() {
        let Some(obj) = widget.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("deck") {
            continue;
        }
        let Some(faces) = obj.get("faceTemplates").and_then(Value::as_array) else {
            continue;
        };
        for face in faces {
            let Some(objects) = face.get("objects").and_then(Value::as_array) else {
                continue;
            };
            for item in objects {
                if item.get("type").and_then(Value::as_str) == Some("html") {
                    return true;
                }
            }
        }
    }
    false
}

fn js_truthy_opt(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn detect_holder_image_widget(state: &Map<String, Value>) -> bool {
    for widget in state.values() {
        let Some(obj) = widget.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("holder") {
            continue;
        }
        for key in ["image", "icon", "text", "textColor", "color", "svgReplaces"] {
            if js_truthy_opt(obj.get(key)) {
                return true;
            }
        }
    }
    false
}

/// Mirrors `LEGACY_MODES` in `client/js/legacymoderegistry.js`.
pub const LEGACY_MODES: &[LegacyModeSpec] = &[
    LegacyModeSpec {
        name: "convertNumericVarParametersToNumbers",
        since: 18,
        detect: detect_var_or_compute,
    },
    LegacyModeSpec {
        name: "useOneAsDefaultForVarParameters",
        since: 18,
        detect: detect_var_or_compute,
    },
    LegacyModeSpec {
        name: "useIframeForHtmlCards",
        since: 19,
        detect: detect_iframe_html_cards,
    },
    LegacyModeSpec {
        name: "disableHolderImageWidget",
        since: 21,
        detect: detect_holder_image_widget,
    },
];
