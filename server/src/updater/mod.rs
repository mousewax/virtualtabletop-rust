pub mod legacy_modes;

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::{bail, Result};
use regex::{Captures, Regex};
use serde_json::{json, Map, Value};

use crate::layout::js_round;
use crate::updater::legacy_modes::LEGACY_MODES;

pub const VERSION: i64 = 24;

static ROUTINE_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Routine$").expect("valid routine key regex"));
static PIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bpinPiece\b").expect("valid pin regex"));
static CLASSIC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bclassicPiece\b").expect("valid classic regex"));
static FONT_SIZE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"font-size"?:"? *([0-9]+) *px"#).expect("valid font-size regex"));
static SKIP_TURN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bskipTurn\b").expect("valid skipTurn regex"));
static MATERIAL_ICONS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(material-icons(?:-(outlined|round|sharp|twotone))?)\b")
        .expect("valid material icons regex")
});
static WS_MULTI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\r\n]|\s{2,}").expect("valid ws multi regex"));
static WS_CSS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bwhite-space(-collapse)?\s*:").expect("valid ws css regex"));
static VAR_EXPR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{[^}]+\}").expect("valid var expr regex"));
static FULL_VAR_EXPR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\$\{[^}]+\}$").expect("valid full var expr regex"));
static BRACE_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{([^}]+)\}").expect("valid brace var regex"));

fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn val_as_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

#[derive(Default)]
struct GlobalProperties {
    v12_drop_shadow_allowed: bool,
    v20_white_space_pre_wrap_for_all_html: bool,
}

/// Upgrade a VTT room/game state object from any version `0..=VERSION` to `VERSION`.
/// Mirrors `FileUpdater()` in `server/fileupdater.mjs`.
pub fn update_file(state: &mut Map<String, Value>) -> Result<()> {
    let v = state
        .get("_meta")
        .and_then(|m| m.get("version"))
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("Room state has invalid meta information."))?;

    if v == VERSION {
        return Ok(());
    }
    if v > VERSION {
        bail!("File version {v} is newer than the supported version {VERSION}.");
    }

    let global = compute_global_properties(state, v);
    update_meta(state, v);

    let keys: Vec<String> = state.keys().cloned().collect();
    for id in keys {
        if let Some(val) = state.get_mut(&id) {
            update_properties(val, v, &global);
        }
    }

    if let Some(meta) = state.get_mut("_meta").and_then(Value::as_object_mut) {
        meta.insert("version".to_string(), Value::from(VERSION));
    }

    Ok(())
}

fn compute_global_properties(state: &Map<String, Value>, v: i64) -> GlobalProperties {
    let mut gp = GlobalProperties {
        v12_drop_shadow_allowed: v < 10,
        v20_white_space_pre_wrap_for_all_html: false,
    };

    if gp.v12_drop_shadow_allowed {
        for properties in state.values() {
            let t = properties.get("type").and_then(Value::as_str);
            if matches!(t, Some("card") | Some("deck") | Some("pile"))
                && has_property_condition(properties, &|p| {
                    js_truthy(p.get("parentChangeRoutine")) || js_truthy(p.get("changeRoutine"))
                })
            {
                gp.v12_drop_shadow_allowed = false;
                break;
            }
            if has_property_condition(properties, &|p| {
                js_truthy(p.get("parentGlobalUpdateRoutine"))
                    || js_truthy(p.get("globalUpdateRoutine"))
            }) {
                gp.v12_drop_shadow_allowed = false;
                break;
            }
        }
    }

    if v < 20 {
        for val in state.values() {
            if v20_white_space_routine_check(val) {
                gp.v20_white_space_pre_wrap_for_all_html = true;
                break;
            }
        }
    }

    gp
}

fn has_property_condition<F>(value: &Value, cond: &F) -> bool
where
    F: Fn(&Map<String, Value>) -> bool,
{
    let Some(obj) = value.as_object() else {
        return false;
    };
    if cond(obj) {
        return true;
    }
    if let Some(t) = obj.get("type").and_then(Value::as_str) {
        for prop in ["onPileCreation", "onEnter", "onLeave"] {
            if let Some(sub) = obj.get(prop) {
                if has_property_condition(sub, cond) {
                    return true;
                }
            }
        }
        if let Some(faces) = obj.get("faces") {
            if let Some(f_obj) = faces.as_object() {
                for face in f_obj.values() {
                    if has_property_condition(face, cond) {
                        return true;
                    }
                }
            } else if let Some(f_arr) = faces.as_array() {
                for face in f_arr {
                    if has_property_condition(face, cond) {
                        return true;
                    }
                }
            }
        }
        if t == "deck" {
            if let Some(cd) = obj.get("cardDefaults") {
                if has_property_condition(cd, cond) {
                    return true;
                }
            }
            if let Some(ct) = obj.get("cardTypes").and_then(Value::as_object) {
                for card_type in ct.values() {
                    if has_property_condition(card_type, cond) {
                        return true;
                    }
                }
            }
            if let Some(fts) = obj.get("faceTemplates") {
                if let Some(ft_arr) = fts.as_array() {
                    for face in ft_arr {
                        if let Some(props) = face.get("properties") {
                            if has_property_condition(props, cond) {
                                return true;
                            }
                        }
                    }
                } else if let Some(ft_obj) = fts.as_object() {
                    for face in ft_obj.values() {
                        if let Some(props) = face.get("properties") {
                            if has_property_condition(props, cond) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

fn update_meta(state: &mut Map<String, Value>, v: i64) {
    let mut modes_to_enable: Vec<&'static str> = Vec::new();
    for spec in LEGACY_MODES {
        if v < spec.since && (spec.detect)(state) {
            modes_to_enable.push(spec.name);
        }
    }

    let Some(meta) = state.get_mut("_meta").and_then(Value::as_object_mut) else {
        return;
    };

    if v < 18 {
        let mut gs = meta
            .get("gameSettings")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        gs.insert("legacyModes".to_string(), Value::Object(Map::new()));
        meta.insert("gameSettings".to_string(), Value::Object(gs));
    }

    if !modes_to_enable.is_empty() {
        let gs = meta
            .entry("gameSettings".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !gs.is_object() {
            *gs = Value::Object(Map::new());
        }
        if let Some(gs_obj) = gs.as_object_mut() {
            let lm = gs_obj
                .entry("legacyModes".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !lm.is_object() {
                *lm = Value::Object(Map::new());
            }
            if let Some(lm_obj) = lm.as_object_mut() {
                for name in modes_to_enable {
                    lm_obj.insert(name.to_string(), Value::Bool(true));
                }
            }
        }
    }
}

fn update_properties(val: &mut Value, v: i64, global: &GlobalProperties) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };

    let has_type = js_truthy(obj.get("type"));
    let is_deck = obj.get("type").and_then(Value::as_str) == Some("deck");

    if !has_type {
        if let Some(faces) = obj.get_mut("faces") {
            if let Some(f_arr) = faces.as_array_mut() {
                for face in f_arr {
                    update_properties(face, v, global);
                }
            } else if let Some(f_obj) = faces.as_object_mut() {
                for face in f_obj.values_mut() {
                    update_properties(face, v, global);
                }
            }
        }
    }

    if is_deck {
        if let Some(cd) = obj.get_mut("cardDefaults") {
            update_properties(cd, v, global);
        }
        if let Some(ct) = obj.get_mut("cardTypes").and_then(Value::as_object_mut) {
            for card_type in ct.values_mut() {
                update_properties(card_type, v, global);
            }
        }
    }

    let routine_keys: Vec<String> = obj
        .keys()
        .filter(|k| ROUTINE_KEY_RE.is_match(k))
        .cloned()
        .collect();
    for key in routine_keys {
        if let Some(routine) = obj.get_mut(&key) {
            update_routine(routine, v, global);
        }
    }

    if v < 4 {
        v4_modify_drop_target_empty_array(obj);
    }
    if v < 5 {
        v5_dynamic_face_properties(obj);
    }
    if v < 6 {
        v6_css_pieces(obj);
    }
    if v < 7 {
        v7_holder_clickable(obj);
    }
    if v < 8 {
        v8_hover_inherit_visible_for_seat(obj);
    }
    if v < 10 {
        v10_grid_offset(obj);
    }
    if v < 12 && global.v12_drop_shadow_allowed {
        v12_hand_drop_shadow(obj);
    }
    if v < 13 {
        v13_enlarge_tiny_labels(obj);
    }
    if v < 14 {
        v14_hide_player_cursors(obj);
    }
    if v < 15 {
        v15_skip_turn_property(obj);
    }
    if v < 17 {
        v17_material_symbols(obj);
    }
    if v < 20 {
        v20_white_space_pre_wrap(obj, global);
    }
    if v < 22 {
        v22_drag_limit_null_sides(obj);
    }
    if v < 24 {
        v24_scoreboard_entry_pane(obj);
    }
}

fn update_routine(val: &mut Value, v: i64, global: &GlobalProperties) {
    let Some(routine) = val.as_array_mut() else {
        return;
    };

    for op in routine.iter_mut() {
        let Some(op_obj) = op.as_object_mut() else {
            continue;
        };
        match op_obj.get("func").and_then(Value::as_str) {
            Some("CLONE") => {
                if let Some(props) = op_obj.get_mut("properties") {
                    update_properties(props, v, global);
                }
            }
            Some("FOREACH") => {
                if let Some(lr) = op_obj.get_mut("loopRoutine") {
                    update_routine(lr, v, global);
                }
            }
            Some("IF") => {
                if let Some(tr) = op_obj.get_mut("thenRoutine") {
                    update_routine(tr, v, global);
                }
                if let Some(er) = op_obj.get_mut("elseRoutine") {
                    update_routine(er, v, global);
                }
            }
            _ => {}
        }
    }

    if v < 2 {
        v2_update_select_default(routine);
    }
    if v < 3 {
        v3_remove_compute_and_random_and_apply_variables(routine);
    }
    if v < 9 {
        v9_numeric_string_sort(routine);
    }
    if v < 11 {
        v11_owner_movexy(routine);
    }
    if v < 15 {
        v15_skip_turn_routine(routine);
    }
    if v < 16 {
        v16_update_count_parameter(routine);
    }
    if v < 23 {
        v23_swap_hands_to_shift(routine);
    }
}

fn v2_update_select_default(routine: &mut [Value]) {
    let mut seen: HashMap<String, bool> = HashMap::new();
    for op in routine {
        let Some(obj) = op.as_object_mut() else {
            continue;
        };
        if obj.get("func").and_then(Value::as_str) != Some("SELECT") {
            continue;
        }
        let collection = obj
            .get("collection")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("DEFAULT")
            .to_string();
        if !obj.contains_key("mode") && seen.get(&collection).copied().unwrap_or(false) {
            obj.insert("mode".to_string(), Value::String("add".to_string()));
        }
        if obj.get("mode").and_then(Value::as_str) == Some("set") {
            obj.shift_remove("mode");
        }
        seen.insert(collection, true);
    }
}

fn escape_v3_string(s: &str, valid: impl Fn(char) -> bool) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if valid(ch) {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    let out = if let Some(rest) = out.strip_prefix("PROPERTY ") {
        format!("PROPERTY\\u0020{rest}")
    } else {
        out
    };
    out.replace(" OF ", "\\u0020OF ")
}

fn v3_remove_compute_and_random_and_apply_variables(routine: &mut Vec<Value>) {
    struct Splice {
        index: usize,
        order: usize,
        op: Value,
    }
    let mut splices: Vec<Splice> = Vec::new();
    let mut order_added = 0usize;
    let mut string_counter = 0usize;
    let mut variable_count = 0usize;

    fn add_temp_set(
        splices: &mut Vec<Splice>,
        order_added: &mut usize,
        idx: usize,
        suffix: &str,
        value: Value,
        missing: &str,
    ) -> String {
        let note = format!(
            "This was added by the automatic file migration because the new expression syntax does not support {missing}."
        );
        splices.push(Splice {
            index: idx,
            order: *order_added,
            op: json!({
                "note": note,
                "func": "SET",
                "collection": "thisButton",
                "property": format!("internal_computeMigration_{suffix}"),
                "value": value
            }),
        });
        *order_added += 1;
        splices.push(Splice {
            index: idx + 1,
            order: *order_added,
            op: json!({
                "note": note,
                "func": "SET",
                "collection": "thisButton",
                "property": format!("internal_computeMigration_{suffix}"),
                "value": null
            }),
        });
        *order_added += 1;
        format!("${{PROPERTY internal_computeMigration_{suffix}}}")
    }

    let remove_vars = |s: &str,
                       idx: usize,
                       splices: &mut Vec<Splice>,
                       order_added: &mut usize,
                       string_counter: &mut usize|
     -> String {
        VAR_EXPR_RE
            .replace_all(s, |caps: &Captures| {
                let matched = caps.get(0).map(|m| m.as_str()).unwrap_or("");
                let escaped = escape_v3_string(matched, |c| {
                    c.is_ascii_alphanumeric() || c == '_' || c == '-'
                });
                let name = format!("internal_computeMigration_existingVariable{}", *string_counter);
                *string_counter += 1;
                splices.push(Splice {
                    index: idx,
                    order: *order_added,
                    op: Value::String(format!(
                        "var {name} = '{escaped}' // This was added by the automatic file migration because the new expression syntax does not support escaping variable expressions."
                    )),
                });
                *order_added += 1;
                format!("${{{name}}}")
            })
            .into_owned()
    };

    fn remove_vars_recursive(
        obj: &mut Map<String, Value>,
        idx: usize,
        splices: &mut Vec<Splice>,
        order_added: &mut usize,
        string_counter: &mut usize,
        remove_vars: &impl Fn(&str, usize, &mut Vec<Splice>, &mut usize, &mut usize) -> String,
    ) {
        let keys: Vec<String> = obj.keys().cloned().collect();
        for key in keys {
            if let Some(mut val) = obj.shift_remove(&key) {
                match &mut val {
                    Value::String(s) if key != "template" => {
                        *s = remove_vars(s, idx, splices, order_added, string_counter);
                    }
                    Value::Object(sub) if !ROUTINE_KEY_RE.is_match(&key) => {
                        remove_vars_recursive(
                            sub,
                            idx,
                            splices,
                            order_added,
                            string_counter,
                            remove_vars,
                        );
                    }
                    _ => {}
                }
                let new_key = remove_vars(&key, idx, splices, order_added, string_counter);
                obj.insert(new_key, val);
            }
        }
    }

    let dissolve_apply_vars = |obj: &mut Map<String, Value>,
                               idx: usize,
                               splices: &mut Vec<Splice>,
                               order_added: &mut usize| {
        let is_compute = obj.get("func").and_then(Value::as_str) == Some("COMPUTE");
        if let Some(apply_vars) = obj.get("applyVariables").and_then(Value::as_array).cloned() {
            for (i, v) in apply_vars.iter().enumerate() {
                let Some(v_obj) = v.as_object() else {
                    continue;
                };
                let Some(param) = v_obj.get("parameter").and_then(Value::as_str) else {
                    continue;
                };
                let var = v_obj.get("variable").and_then(Value::as_str);
                let tpl = v_obj.get("template").and_then(Value::as_str);
                let prop = v_obj.get("property").and_then(Value::as_str);
                let widget = v_obj.get("widget").and_then(Value::as_str);

                if is_compute && var.is_none() {
                    if let Some(t) = tpl {
                        let converted = BRACE_VAR_RE
                            .replace_all(t, |c: &Captures| {
                                let inner = c.get(1).map(|m| m.as_str()).unwrap_or("");
                                format!(
                                    "${{{}}}",
                                    escape_v3_string(inner, |ch| ch.is_ascii_alphanumeric()
                                        || ch == '_'
                                        || ch == '-')
                                )
                            })
                            .into_owned();
                        let expr = add_temp_set(
                            splices,
                            order_added,
                            idx,
                            &format!("applyVariables{i}"),
                            Value::String(converted),
                            "templates in operands",
                        );
                        obj.insert(param.to_string(), Value::String(expr));
                        continue;
                    }
                }
                if let Some(vv) = var.filter(|s| !s.is_empty()) {
                    obj.insert(
                        param.to_string(),
                        Value::String(format!(
                            "${{{}}}",
                            escape_v3_string(vv, |ch| ch.is_ascii_alphanumeric()
                                || ch == '_'
                                || ch == '-')
                        )),
                    );
                } else if let Some(t) = tpl.filter(|s| !s.is_empty()) {
                    let converted = BRACE_VAR_RE
                        .replace_all(t, |c: &Captures| {
                            let inner = c.get(1).map(|m| m.as_str()).unwrap_or("");
                            format!(
                                "${{{}}}",
                                escape_v3_string(inner, |ch| ch.is_ascii_alphanumeric()
                                    || ch == '_'
                                    || ch == '-')
                            )
                        })
                        .into_owned();
                    obj.insert(param.to_string(), Value::String(converted));
                } else if let (Some(p), Some(w)) = (
                    prop.filter(|s| !s.is_empty()),
                    widget.filter(|s| !s.is_empty()),
                ) {
                    let ep = escape_v3_string(p, |ch| {
                        ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '_' | '-')
                    });
                    let ew = escape_v3_string(w, |ch| {
                        ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '_' | '-')
                    });
                    obj.insert(
                        param.to_string(),
                        Value::String(format!("${{PROPERTY {ep} OF {ew}}}")),
                    );
                } else if let Some(p) = prop.filter(|s| !s.is_empty()) {
                    let ep = escape_v3_string(p, |ch| {
                        ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '_' | '-')
                    });
                    obj.insert(
                        param.to_string(),
                        Value::String(format!("${{PROPERTY {ep}}}")),
                    );
                }
            }
        }
        obj.shift_remove("applyVariables");
    };

    const OPERANDS_AFTER: &[&str] = &[
        "!",
        "hypot",
        "min",
        "max",
        "sin",
        "cos",
        "tan",
        "abs",
        "cbrt",
        "ceil",
        "exp",
        "floor",
        "log",
        "log10",
        "log2",
        "round",
        "sign",
        "sqrt",
        "trunc",
        "parseFloat",
        "from",
        "isArray",
        "push",
        "setIndex",
        "randInt",
        "randRange",
    ];
    const NO_OPERAND_BEFORE_EXTRA: &[&str] = &[
        "random", "E", "LN2", "LN10", "LOG2E", "LOG10E", "PI", "SQRT1_2", "SQRT2",
    ];
    const LESS_THAN_TWO: &[&str] = &[
        "E",
        "LN2",
        "LN10",
        "LOG2E",
        "LOG10E",
        "PI",
        "SQRT1_2",
        "SQRT2",
        "!",
        "abs",
        "cbrt",
        "ceil",
        "cos",
        "exp",
        "floor",
        "log",
        "log10",
        "log2",
        "random",
        "round",
        "sign",
        "sin",
        "sqrt",
        "tan",
        "trunc",
        "length",
        "toLocaleLowerCase",
        "toLocaleUpperCase",
        "toLowerCase",
        "toUpperCase",
        "trim",
        "trimEnd",
        "trimStart",
        "from",
        "isArray",
        "pop",
        "reverse",
        "shift",
        "sort",
        "parseFloat",
        "push",
        "unshift",
    ];
    const THREE_OPERANDS: &[&str] = &["slice", "randRange", "substr", "replace", "replaceAll"];
    const OTHER_VALID: &[&str] = &[
        "=",
        "+",
        "-",
        "*",
        "**",
        "/",
        "%",
        "<",
        "<=",
        "==",
        "!=",
        ">=",
        ">",
        "&&",
        "||",
        "pow",
        "charAt",
        "charCodeAt",
        "codePointAt",
        "concat",
        "includes",
        "endsWith",
        "indexOf",
        "lastIndexOf",
        "localeCompare",
        "match",
        "padEnd",
        "padStart",
        "repeat",
        "search",
        "split",
        "startsWith",
        "toFixed",
        "getIndex",
        "concatArray",
        "join",
    ];

    for (i, item) in routine.iter_mut().enumerate() {
        let Some(op_obj) = item.as_object_mut() else {
            continue;
        };
        if !js_truthy(op_obj.get("func")) {
            continue;
        }

        remove_vars_recursive(
            op_obj,
            i,
            &mut splices,
            &mut order_added,
            &mut string_counter,
            &remove_vars,
        );
        dissolve_apply_vars(op_obj, i, &mut splices, &mut order_added);
        let func = op_obj
            .get("func")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if func == "CLONE" {
            if let Some(props) = op_obj.get_mut("properties").and_then(Value::as_object_mut) {
                dissolve_apply_vars(props, i, &mut splices, &mut order_added);
            }
        }

        if func == "COMPUTE" {
            let op_snapshot = op_obj.clone();
            let variable_raw = op_snapshot
                .get("variable")
                .and_then(Value::as_str)
                .unwrap_or("COMPUTE")
                .to_string();
            let operation_raw = op_snapshot
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or("+")
                .to_string();

            let mut to_variable = |s: &str,
                                   splices: &mut Vec<Splice>,
                                   order_added: &mut usize|
             -> String {
                if s.starts_with("${PROPERTY ") {
                    let nv =
                        format!("internal_computeMigration_propertyToVariable{variable_count}");
                    variable_count += 1;
                    splices.push(Splice {
                            index: i,
                            order: *order_added,
                            op: Value::String(format!(
                                "var {nv} = {s} // This was added by the automatic file migration because the new expression syntax does not support using widget properties as variable name or operation."
                            )),
                        });
                    *order_added += 1;
                    format!("${{{nv}}}")
                } else {
                    s.to_string()
                }
            };

            let get_op =
                |name: &str, splices: &mut Vec<Splice>, order_added: &mut usize| -> String {
                    match op_snapshot.get(name) {
                        None => "1".to_string(),
                        Some(v) => {
                            let s = serde_json::to_string(v).unwrap_or_default();
                            if s == "[]" || s == "{}" {
                                s
                            } else if v.is_object() || v.is_array() {
                                add_temp_set(
                                    splices,
                                    order_added,
                                    i,
                                    name,
                                    v.clone(),
                                    "non-empty object literals",
                                )
                            } else if let Some(str_val) = v.as_str() {
                                if FULL_VAR_EXPR_RE.is_match(str_val) {
                                    str_val.to_string()
                                } else {
                                    format!(
                                        "'{}'",
                                        escape_v3_string(str_val, |c| {
                                            let code = c as u32;
                                            (0x20..=0x7e).contains(&code) && c != '\''
                                        })
                                    )
                                }
                            } else {
                                v.to_string()
                            }
                        }
                    }
                };

            let mut expr = if FULL_VAR_EXPR_RE.is_match(&variable_raw) {
                let tv = to_variable(&variable_raw, &mut splices, &mut order_added);
                let inner = tv
                    .strip_prefix("${")
                    .and_then(|s| s.strip_suffix('}'))
                    .unwrap_or(&tv);
                format!("var ${inner} = ")
            } else {
                format!(
                    "var {} = ",
                    escape_v3_string(&variable_raw, |c| {
                        c.is_ascii_alphanumeric() || c == '_' || c == '-'
                    })
                )
            };

            let no_before = OPERANDS_AFTER.contains(&operation_raw.as_str())
                || NO_OPERAND_BEFORE_EXTRA.contains(&operation_raw.as_str());
            if !no_before {
                expr.push_str(&format!(
                    "{} ",
                    get_op("operand1", &mut splices, &mut order_added)
                ));
            }

            if FULL_VAR_EXPR_RE.is_match(&operation_raw) {
                let tv = to_variable(&operation_raw, &mut splices, &mut order_added);
                let inner = tv
                    .strip_prefix("${")
                    .and_then(|s| s.strip_suffix('}'))
                    .unwrap_or(&tv);
                expr.push_str(&format!("🧮{inner}"));
            } else {
                expr.push_str(&operation_raw);
            }

            if OPERANDS_AFTER.contains(&operation_raw.as_str()) {
                expr.push_str(&format!(
                    " {}",
                    get_op("operand1", &mut splices, &mut order_added)
                ));
            }
            if !LESS_THAN_TWO.contains(&operation_raw.as_str()) {
                expr.push_str(&format!(
                    " {}",
                    get_op("operand2", &mut splices, &mut order_added)
                ));
            }
            if THREE_OPERANDS.contains(&operation_raw.as_str()) {
                expr.push_str(&format!(
                    " {}",
                    get_op("operand3", &mut splices, &mut order_added)
                ));
            }

            if let Some(note) = ["note", "Note", "comment", "Comment"]
                .iter()
                .find_map(|k| op_snapshot.get(*k).and_then(Value::as_str))
            {
                expr.push_str(&format!(" // {note}"));
            }

            let is_valid_op = FULL_VAR_EXPR_RE.is_match(&operation_raw)
                || OPERANDS_AFTER.contains(&operation_raw.as_str())
                || NO_OPERAND_BEFORE_EXTRA.contains(&operation_raw.as_str())
                || LESS_THAN_TWO.contains(&operation_raw.as_str())
                || THREE_OPERANDS.contains(&operation_raw.as_str())
                || OTHER_VALID.contains(&operation_raw.as_str());

            let mut new_op = Value::String(expr);
            if !is_valid_op {
                let escaped_var = escape_v3_string(&variable_raw, |c| {
                    c.is_ascii_alphanumeric() || c == '_' || c == '-'
                });
                splices.push(Splice {
                    index: i,
                    order: order_added,
                    op: Value::String(format!(
                        "var internal_computeMigration_isVariableNull = ${{{escaped_var}}} == null // This was added by the automatic file migration because the COMPUTE used an invalid operation which leads to different results with the new expression syntax."
                    )),
                });
                order_added += 1;
                new_op = json!({
                    "note": "This was added by the automatic file migration because the COMPUTE used an invalid operation which leads to different results with the new expression syntax.",
                    "func": "IF",
                    "condition": "${internal_computeMigration_isVariableNull}",
                    "thenRoutine": [format!("var {escaped_var} = 0")]
                });
            }

            if let Some(skip) = op_snapshot.get("skip").filter(|s| js_truthy(Some(*s))) {
                let cond = add_temp_set(
                    &mut splices,
                    &mut order_added,
                    i,
                    "skip",
                    skip.clone(),
                    "skip",
                );
                new_op = json!({
                    "func": "IF",
                    "condition": cond,
                    "elseRoutine": [new_op]
                });
            }
            *item = new_op;
            continue;
        }

        if func == "INPUT" {
            if let Some(fields) = op_obj.get_mut("fields").and_then(Value::as_array_mut) {
                for field in fields {
                    if let Some(f_obj) = field.as_object_mut() {
                        dissolve_apply_vars(f_obj, i, &mut splices, &mut order_added);
                    }
                }
            }
        }

        if func == "RANDOM" {
            let op_snapshot = op_obj.clone();
            let var_name = op_snapshot
                .get("variable")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("RANDOM");
            let min_val = op_snapshot
                .get("min")
                .map(Value::to_string)
                .unwrap_or_else(|| "1".to_string());
            let max_val = op_snapshot
                .get("max")
                .map(Value::to_string)
                .unwrap_or_else(|| "10".to_string());
            let mut expr = format!(
                "var {} = randInt {min_val} {max_val}",
                escape_v3_string(var_name, |c| {
                    c.is_ascii_alphanumeric() || c == '_' || c == '-'
                })
            );
            if let Some(note) = ["note", "Note", "comment", "Comment"]
                .iter()
                .find_map(|k| op_snapshot.get(*k).and_then(Value::as_str))
            {
                expr.push_str(&format!(" // {note}"));
            }
            let mut new_op = Value::String(expr);
            if let Some(skip) = op_snapshot.get("skip").filter(|s| js_truthy(Some(*s))) {
                let cond = add_temp_set(
                    &mut splices,
                    &mut order_added,
                    i,
                    "skip",
                    skip.clone(),
                    "skip",
                );
                new_op = json!({
                    "func": "IF",
                    "condition": cond,
                    "elseRoutine": [new_op]
                });
            }
            *item = new_op;
        }
    }

    splices.sort_by(|a, b| {
        if a.index == b.index {
            b.order.cmp(&a.order)
        } else {
            b.index.cmp(&a.index)
        }
    });
    for splice in splices {
        let idx = splice.index.min(routine.len());
        routine.insert(idx, splice.op);
    }
}

fn v4_modify_drop_target_empty_array(props: &mut Map<String, Value>) {
    if props
        .get("dropTarget")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        props.insert("dropTarget".to_string(), Value::Object(Map::new()));
    }
}

fn v5_dynamic_face_properties(props: &mut Map<String, Value>) {
    let Some(faces) = props.get_mut("faceTemplates").and_then(Value::as_array_mut) else {
        return;
    };
    for face in faces {
        let Some(objects) = face.get_mut("objects").and_then(Value::as_array_mut) else {
            continue;
        };
        for object in objects {
            let Some(obj) = object.as_object_mut() else {
                continue;
            };
            let is_static = obj.get("valueType").and_then(Value::as_str) == Some("static");
            if !is_static && js_truthy(obj.get("value")) {
                if let Some(val) = obj.shift_remove("value") {
                    let dp = obj
                        .entry("dynamicProperties".to_string())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if !dp.is_object() {
                        *dp = Value::Object(Map::new());
                    }
                    if let Some(dp_obj) = dp.as_object_mut() {
                        dp_obj.insert("value".to_string(), val);
                    }
                }
            }
            obj.shift_remove("valueType");
        }
    }
}

fn v6_css_pieces(props: &mut Map<String, Value>) {
    let Some(classes) = props
        .get("classes")
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return;
    };
    if PIN_RE.is_match(&classes) {
        let height = val_as_f64(props.get("height"));
        if js_truthy(props.get("text"))
            || js_truthy(props.get("css"))
            || !js_truthy(props.get("height"))
            || height.is_some_and(|h| h > 60.0)
        {
            props.insert(
                "classes".to_string(),
                Value::String(PIN_RE.replace(&classes, "legacyPinPiece").into_owned()),
            );
        } else if let Some(h) = height {
            let length = js_round(50.0 + 30.0 * (h - 28.5) / 15.33) as i64;
            if length != 80 {
                props.insert(
                    "css".to_string(),
                    Value::String(format!("--pinLength: {length}")),
                );
            }
            props.insert("width".to_string(), Value::from(35.85));
        }
    } else if CLASSIC_RE.is_match(&classes) {
        let width = val_as_f64(props.get("width"));
        let height = val_as_f64(props.get("height"));
        if js_truthy(props.get("text"))
            || js_truthy(props.get("css"))
            || width.is_some_and(|w| w < 74.0)
            || height.is_some_and(|h| h < 87.0)
        {
            props.insert(
                "classes".to_string(),
                Value::String(
                    CLASSIC_RE
                        .replace(&classes, "legacyClassicPiece")
                        .into_owned(),
                ),
            );
        } else {
            let x = val_as_f64(props.get("x")).unwrap_or(f64::NAN) + 17.0;
            let y = val_as_f64(props.get("y")).unwrap_or(f64::NAN) + 3.0;
            if x.is_finite() {
                props.insert("x".to_string(), Value::from(x));
            }
            if y.is_finite() {
                props.insert("y".to_string(), Value::from(y));
            }
            props.insert("width".to_string(), Value::from(56));
            props.insert("height".to_string(), Value::from(84));
        }
    }
}

fn v7_holder_clickable(props: &mut Map<String, Value>) {
    if js_truthy(props.get("clickRoutine"))
        && !js_truthy(props.get("clickable"))
        && props.get("type").and_then(Value::as_str) == Some("holder")
    {
        props.insert("clickable".to_string(), Value::Bool(false));
    }
}

fn v8_hover_inherit_visible_for_seat(props: &mut Map<String, Value>) {
    if js_truthy(props.get("onlyVisibleForSeat")) {
        props.insert("hoverInheritVisibleForSeat".to_string(), Value::Bool(false));
    }
}

fn v9_numeric_string_sort(routine: &mut [Value]) {
    for item in routine {
        if let Value::String(s) = item {
            *s = s.replacen("numericSort", "numericStringSort", 1);
        }
    }
}

fn v10_grid_offset(props: &mut Map<String, Value>) {
    let Some(grid) = props.get_mut("grid") else {
        return;
    };
    let adjust = |entry: &mut Value| {
        let Some(obj) = entry.as_object_mut() else {
            return;
        };
        let gx = val_as_f64(obj.get("x")).unwrap_or(f64::NAN);
        let gy = val_as_f64(obj.get("y")).unwrap_or(f64::NAN);
        let xa = -gx * 0.5;
        let ya = -gy * 0.5;
        let ox = val_as_f64(obj.get("offsetX")).unwrap_or(0.0) + xa;
        let oy = val_as_f64(obj.get("offsetY")).unwrap_or(0.0) + ya;
        if ox.is_finite() {
            obj.insert("offsetX".to_string(), Value::from(ox));
        }
        if oy.is_finite() {
            obj.insert("offsetY".to_string(), Value::from(oy));
        }
        for key in ["minX", "maxX"] {
            if let Some(n) = val_as_f64(obj.get(key)) {
                obj.insert(key.to_string(), Value::from(n + xa));
            }
        }
        for key in ["minY", "maxY"] {
            if let Some(n) = val_as_f64(obj.get(key)) {
                obj.insert(key.to_string(), Value::from(n + ya));
            }
        }
    };

    if let Some(arr) = grid.as_array_mut() {
        for entry in arr {
            adjust(entry);
        }
    } else if let Some(obj) = grid.as_object_mut() {
        for entry in obj.values_mut() {
            adjust(entry);
        }
    }
}

fn v11_owner_movexy(routine: &mut [Value]) {
    for op in routine {
        if let Some(obj) = op.as_object_mut() {
            if obj.get("func").and_then(Value::as_str) == Some("MOVEXY")
                && !obj.contains_key("resetOwner")
            {
                obj.insert("resetOwner".to_string(), Value::Bool(false));
            }
        }
    }
}

fn v12_hand_drop_shadow(props: &mut Map<String, Value>) {
    if props.get("type").and_then(Value::as_str) == Some("holder")
        && js_truthy(props.get("childrenPerOwner"))
        && !js_truthy(props.get("enterRoutine"))
        && !js_truthy(props.get("leaveRoutine"))
        && !js_truthy(props.get("changeRoutine"))
    {
        props.insert("dropShadow".to_string(), Value::Bool(true));
    }
}

fn v13_enlarge_tiny_labels(props: &mut Map<String, Value>) {
    if props.get("type").and_then(Value::as_str) != Some("label") {
        return;
    }
    let css_str = serde_json::to_string(props.get("css").unwrap_or(&Value::String(String::new())))
        .unwrap_or_default();
    let font_size = FONT_SIZE_RE
        .captures(&css_str)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<f64>().ok())
        .unwrap_or(16.0);
    let height = val_as_f64(props.get("height"))
        .filter(|h| *h != 0.0)
        .unwrap_or(20.0);
    if height < font_size + 2.0 {
        props.insert("height".to_string(), Value::from(font_size + 2.0));
    }
}

fn v14_hide_player_cursors(props: &mut Map<String, Value>) {
    if props.get("type").and_then(Value::as_str) == Some("holder")
        && js_truthy(props.get("childrenPerOwner"))
    {
        props.insert("hidePlayerCursors".to_string(), Value::Bool(true));
    }
}

fn v15_skip_turn_property(props: &mut Map<String, Value>) {
    if let Some(val) = props.shift_remove("skipTurn") {
        props.insert("skipTurnFileUpdater".to_string(), val);
    }
}

fn v15_skip_turn_routine(routine: &mut [Value]) {
    for op in routine {
        if let Ok(serialized) = serde_json::to_string(op) {
            let replaced = SKIP_TURN_RE.replace_all(&serialized, "skipTurnFileUpdater");
            if let Ok(updated) = serde_json::from_str::<Value>(&replaced) {
                *op = updated;
            }
        }
    }
}

fn v16_update_count_parameter(routine: &mut [Value]) {
    for op in routine.iter_mut() {
        let Some(obj) = op.as_object_mut() else {
            continue;
        };
        let func = obj.get("func").and_then(Value::as_str).unwrap_or("");
        if !matches!(func, "FLIP" | "MOVE" | "MOVEXY" | "ROTATE") {
            continue;
        }
        let Some(count) = obj.get("count").cloned() else {
            continue;
        };
        if !js_truthy(Some(&count)) {
            obj.insert("count".to_string(), Value::String("all".to_string()));
        } else if let Some(s) = count.as_str().filter(|s| s.contains('$')) {
            let func_owned = func.to_string();
            let mut else_branch = obj.clone();
            else_branch.insert("count".to_string(), Value::String("all".to_string()));
            let then_branch = obj.clone();
            *op = json!({
                "note": format!("This was added by the automatic file migration because the behavior of {func_owned} with count=0 changed."),
                "func": "IF",
                "condition": s,
                "thenRoutine": [then_branch],
                "elseRoutine": [else_branch]
            });
        }
    }
}

fn v17_material_symbols(props: &mut Map<String, Value>) {
    for val in props.values_mut() {
        v17_walk(val);
    }
}

fn v17_walk(val: &mut Value) {
    match val {
        Value::String(s) => {
            *s = MATERIAL_ICONS_RE
                .replace_all(s, "material-symbols")
                .into_owned();
        }
        Value::Array(arr) => {
            for item in arr {
                v17_walk(item);
            }
        }
        Value::Object(obj) => {
            for v in obj.values_mut() {
                v17_walk(v);
            }
        }
        _ => {}
    }
}

fn v20_white_space_routine_check(val: &Value) -> bool {
    match val {
        Value::Array(arr) => arr.iter().any(v20_white_space_routine_check),
        Value::Object(obj) => {
            if obj.values().any(v20_white_space_routine_check) {
                return true;
            }
            obj.get("func").and_then(Value::as_str) == Some("SET")
                && obj.get("property").and_then(Value::as_str) == Some("html")
        }
        _ => false,
    }
}

fn has_multiple_ws_or_newline(s: &str) -> bool {
    WS_MULTI_RE.is_match(s)
}

fn is_nested_css(css: &Value) -> bool {
    css.as_object()
        .is_some_and(|obj| obj.values().any(Value::is_object))
}

fn css_has_white_space(css: Option<&Value>) -> bool {
    match css {
        Some(Value::String(s)) => WS_CSS_RE.is_match(s),
        Some(v) if is_nested_css(v) => {
            let obj = v.as_object();
            css_has_white_space(obj.and_then(|o| o.get("")))
                || css_has_white_space(obj.and_then(|o| o.get("inline")))
                || css_has_white_space(obj.and_then(|o| o.get("default")))
        }
        Some(Value::Object(obj)) => {
            js_truthy(obj.get("white-space")) || js_truthy(obj.get("white-space-collapse"))
        }
        _ => false,
    }
}

fn add_white_space_pre_wrap(css: Option<Value>) -> Value {
    match css {
        None | Some(Value::Null) => Value::String("white-space: pre-wrap".to_string()),
        Some(Value::String(s)) if s.is_empty() => {
            Value::String("white-space: pre-wrap".to_string())
        }
        Some(Value::String(s)) => Value::String(format!("{s}; white-space: pre-wrap")),
        Some(mut v) if is_nested_css(&v) => {
            if let Some(obj) = v.as_object_mut() {
                let existing = obj
                    .shift_remove("default")
                    .unwrap_or_else(|| Value::Object(Map::new()));
                obj.insert(
                    "default".to_string(),
                    add_white_space_pre_wrap(Some(existing)),
                );
            }
            v
        }
        Some(Value::Object(mut obj)) => {
            obj.insert(
                "white-space".to_string(),
                Value::String("pre-wrap".to_string()),
            );
            Value::Object(obj)
        }
        Some(other) => other,
    }
}

fn v20_white_space_pre_wrap(props: &mut Map<String, Value>, global: &GlobalProperties) {
    if props.get("type").and_then(Value::as_str) == Some("deck") {
        if let Some(faces) = props.get_mut("faceTemplates").and_then(Value::as_array_mut) {
            for face in faces {
                let Some(objects) = face.get_mut("objects").and_then(Value::as_array_mut) else {
                    continue;
                };
                for object in objects {
                    let Some(obj) = object.as_object_mut() else {
                        continue;
                    };
                    if obj.get("type").and_then(Value::as_str) == Some("html")
                        && js_truthy(obj.get("value"))
                    {
                        let val_str = obj
                            .get("value")
                            .and_then(Value::as_str)
                            .map(String::from)
                            .unwrap_or_else(|| {
                                obj.get("value").map(Value::to_string).unwrap_or_default()
                            });
                        if has_multiple_ws_or_newline(&val_str)
                            && !css_has_white_space(obj.get("css"))
                        {
                            let updated = add_white_space_pre_wrap(obj.shift_remove("css"));
                            obj.insert("css".to_string(), updated);
                        }
                    }
                }
            }
        }
    }

    let has_type = js_truthy(props.get("type"));
    let html_has_ws = props
        .get("html")
        .and_then(Value::as_str)
        .is_some_and(has_multiple_ws_or_newline);
    let inherits_html = props
        .get("inheritFrom")
        .and_then(|v| serde_json::to_string(v).ok())
        .is_some_and(|s| s.contains("\"html\""));
    let all_html_flag = props.get("html").is_some_and(Value::is_string)
        && global.v20_white_space_pre_wrap_for_all_html;

    if (!has_type && (html_has_ws || inherits_html))
        || (all_html_flag && !css_has_white_space(props.get("css")))
    {
        let updated = add_white_space_pre_wrap(props.shift_remove("css"));
        props.insert("css".to_string(), updated);
    }
}

fn v22_drag_limit_null_sides(props: &mut Map<String, Value>) {
    let Some(limit) = props.get_mut("dragLimit").and_then(Value::as_object_mut) else {
        return;
    };
    for key in ["minX", "maxX", "minY", "maxY"] {
        if limit.get(key) == Some(&Value::Null) {
            limit.insert(key.to_string(), Value::from(0));
        }
    }
}

fn v23_swap_hands_to_shift(routine: &mut Vec<Value>) {
    for i in (0..routine.len()).rev() {
        let is_swap = routine[i]
            .get("func")
            .and_then(Value::as_str)
            .is_some_and(|f| f == "SWAPHANDS");
        if !is_swap {
            continue;
        }
        let Some(op) = routine[i].as_object_mut() else {
            continue;
        };
        op.insert("func".to_string(), Value::String("SHIFT".to_string()));
        if !op.contains_key("keepOrder") {
            op.insert("keepOrder".to_string(), Value::Bool(false));
        }
        let source = op.shift_remove("source");
        match source {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s == "all" => {}
            Some(Value::String(s)) => {
                op.insert("holders".to_string(), Value::String(s));
            }
            Some(other) => {
                op.insert(
                    "holders".to_string(),
                    Value::String("internal_swapHandsMigration".to_string()),
                );
                routine.insert(
                    i,
                    json!({
                        "note": "This was added by the automatic file migration because SHIFT passes the widgets along a list of holders in the order it is written in.",
                        "func": "SELECT",
                        "type": "seat",
                        "property": "id",
                        "relation": "in",
                        "value": other,
                        "collection": "internal_swapHandsMigration"
                    }),
                );
            }
        }
    }
}

fn v24_scoreboard_entry_pane(props: &mut Map<String, Value>) {
    if props.get("type").and_then(Value::as_str) == Some("scoreboard")
        && !props.contains_key("scoreEntry")
    {
        props.insert("scoreEntry".to_string(), Value::String("pane".to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_v21_to_v24() {
        let mut state: Map<String, Value> = serde_json::from_value(json!({
            "_meta": { "version": 21 },
            "p1": { "id": "p1", "dragLimit": { "minX": null, "maxX": 100 } },
            "b1": { "id": "b1", "clickRoutine": [{ "func": "SWAPHANDS", "source": ["s1", "s2"] }] },
            "sb": { "id": "sb", "type": "scoreboard" }
        }))
        .unwrap();

        update_file(&mut state).expect("upgrade");
        assert_eq!(state["_meta"]["version"], VERSION);
        assert_eq!(state["p1"]["dragLimit"]["minX"], 0);
        assert_eq!(state["p1"]["dragLimit"]["maxX"], 100);
        assert_eq!(state["sb"]["scoreEntry"], "pane");

        let cr = state["b1"]["clickRoutine"].as_array().unwrap();
        assert_eq!(cr.len(), 2);
        assert_eq!(cr[0]["func"], "SELECT");
        assert_eq!(cr[1]["func"], "SHIFT");
        assert_eq!(cr[1]["keepOrder"], false);
        assert_eq!(cr[1]["holders"], "internal_swapHandsMigration");
    }

    #[test]
    fn detects_legacy_modes_for_old_versions() {
        let mut state: Map<String, Value> = serde_json::from_value(json!({
            "_meta": { "version": 1 },
            "h1": { "id": "h1", "type": "holder", "text": "Hand" },
            "b1": { "id": "b1", "clickRoutine": ["var x = 1 + 2"] }
        }))
        .unwrap();

        update_file(&mut state).expect("upgrade");
        let modes = state["_meta"]["gameSettings"]["legacyModes"]
            .as_object()
            .unwrap();
        assert_eq!(
            modes.get("convertNumericVarParametersToNumbers"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            modes.get("useOneAsDefaultForVarParameters"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            modes.get("disableHolderImageWidget"),
            Some(&Value::Bool(true))
        );
    }
}
