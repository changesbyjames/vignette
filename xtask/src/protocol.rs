//! Typed obs-websocket requests, generated from the vendored protocol description for the
//! requests the runtime sends. Each request is a struct of its fields with a `Request` impl naming
//! its type and response struct. Response fields are all optional: OBS omits some (no program
//! scene), and the runtime decides what a missing one means.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::Value;

/// The requests the runtime sends: what convergence needs, and the one-shot ones plugins use.
const USED: &[&str] = &[
    "GetVersion",
    "GetInputKindList",
    "GetSceneList",
    "GetCurrentProgramScene",
    "GetInputList",
    "GetInputSettings",
    "GetInputMute",
    "GetInputVolume",
    "GetInputAudioBalance",
    "GetInputAudioSyncOffset",
    "GetInputAudioMonitorType",
    "GetInputAudioTracks",
    "GetSourceFilterList",
    "GetSceneItemList",
    "GetSceneItemId",
    "GetSceneItemTransform",
    "CreateScene",
    "RemoveScene",
    "CreateInput",
    "RemoveInput",
    "SetInputSettings",
    "SetInputMute",
    "SetInputVolume",
    "SetInputAudioBalance",
    "SetInputAudioSyncOffset",
    "SetInputAudioMonitorType",
    "SetInputAudioTracks",
    "CreateSourceFilter",
    "RemoveSourceFilter",
    "SetSourceFilterIndex",
    "SetSourceFilterSettings",
    "CreateSceneItem",
    "RemoveSceneItem",
    "SetSceneItemTransform",
    "SetSceneItemIndex",
    "SetSceneItemEnabled",
    "SetCurrentProgramScene",
    "TriggerMediaInputAction",
    "PressInputPropertiesButton",
    "CallVendorRequest",
];

pub fn generate(protocol_path: &Path) -> String {
    let text = std::fs::read_to_string(protocol_path).expect("read protocol.json");
    let protocol: Value = serde_json::from_str(&text).expect("protocol.json is JSON");
    let requests = protocol["requests"].as_array().expect("protocol.json lists requests");
    let mut out = crate::header("reference/obs-websocket/protocol.json (obs-websocket 5.7.4)");
    out.push_str(
        "//! Typed obs-websocket requests: one struct per request the runtime sends, and its response.\n\n\
         use serde::{Deserialize, Serialize};\n\n\
         use crate::json::JsonObject;\n\
         use super::client::Request;\n\n",
    );
    for name in USED {
        let request = requests
            .iter()
            .find(|request| request["requestType"] == *name)
            .unwrap_or_else(|| panic!("protocol.json has no request {name}"));
        emit_request(&mut out, name, request);
    }
    out
}

fn emit_request(out: &mut String, name: &str, request: &Value) {
    let description = request["description"].as_str().unwrap_or_default();
    let summary = description.lines().next().unwrap_or_default();
    let fields = request["requestFields"].as_array().cloned().unwrap_or_default();
    let responses = request["responseFields"].as_array().cloned().unwrap_or_default();
    // Fields named like `inputSettings.someKey` describe nested members; only top-level ones are fields.
    let fields: Vec<&Value> =
        fields.iter().filter(|field| !field["valueName"].as_str().unwrap_or_default().contains('.')).collect();
    let responses: Vec<&Value> =
        responses.iter().filter(|field| !field["valueName"].as_str().unwrap_or_default().contains('.')).collect();

    writeln!(out, "/// {summary}").unwrap();
    writeln!(out, "#[derive(Debug, Clone, Default, PartialEq, Serialize)]").unwrap();
    writeln!(out, "#[serde(rename_all = \"camelCase\")]").unwrap();
    if fields.is_empty() {
        writeln!(out, "pub struct {name} {{}}\n").unwrap();
    } else {
        writeln!(out, "pub struct {name} {{").unwrap();
        for field in &fields {
            let field_name = field["valueName"].as_str().unwrap();
            let optional = field["valueOptional"].as_bool().unwrap_or(false);
            let rust_type = rust_type(field["valueType"].as_str().unwrap());
            if let Some(doc) = field["valueDescription"].as_str() {
                writeln!(out, "    /// {}", doc.replace('\n', " ")).unwrap();
            }
            let serializer = serializer(field["valueType"].as_str().unwrap(), optional);
            if optional {
                writeln!(out, "    #[serde(skip_serializing_if = \"Option::is_none\"{serializer})]").unwrap();
                writeln!(out, "    pub {}: Option<{rust_type}>,", snake(field_name)).unwrap();
            } else {
                if !serializer.is_empty() {
                    writeln!(out, "    #[serde({})]", serializer.trim_start_matches(", ")).unwrap();
                }
                writeln!(out, "    pub {}: {rust_type},", snake(field_name)).unwrap();
            }
        }
        writeln!(out, "}}\n").unwrap();
    }

    writeln!(out, "/// The response to [`{name}`].").unwrap();
    writeln!(out, "#[derive(Debug, Clone, Default, PartialEq, Deserialize)]").unwrap();
    writeln!(out, "#[serde(rename_all = \"camelCase\", default)]").unwrap();
    if responses.is_empty() {
        writeln!(out, "pub struct {name}Response {{}}\n").unwrap();
    } else {
        writeln!(out, "pub struct {name}Response {{").unwrap();
        for field in &responses {
            let field_name = field["valueName"].as_str().unwrap();
            if let Some(doc) = field["valueDescription"].as_str() {
                writeln!(out, "    /// {}", doc.replace('\n', " ")).unwrap();
            }
            let rust_type = rust_type(field["valueType"].as_str().unwrap());
            writeln!(out, "    pub {}: Option<{rust_type}>,", snake(field_name)).unwrap();
        }
        writeln!(out, "}}\n").unwrap();
    }

    writeln!(out, "impl Request for {name} {{").unwrap();
    writeln!(out, "    const TYPE: &'static str = \"{name}\";").unwrap();
    writeln!(out, "    type Response = {name}Response;").unwrap();
    writeln!(out, "}}\n").unwrap();
}

fn rust_type(value_type: &str) -> &'static str {
    match value_type {
        "String" => "String",
        "Number" => "f64",
        "Boolean" => "bool",
        "Object" => "JsonObject",
        "Array<Object>" => "Vec<JsonObject>",
        "Array<String>" => "Vec<String>",
        "Any" => "serde_json::Value",
        other => panic!("protocol.json uses an unknown value type {other}"),
    }
}

/// Numbers are sent as integers when they are whole, as JavaScript clients send them.
fn serializer(value_type: &str, optional: bool) -> &'static str {
    match (value_type, optional) {
        ("Number", false) => ", serialize_with = \"crate::json::serialize_number\"",
        ("Number", true) => ", serialize_with = \"crate::json::serialize_optional_number\"",
        _ => "",
    }
}

fn snake(name: &str) -> String {
    let mut out = String::new();
    for (index, character) in name.chars().enumerate() {
        if character.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(character.to_ascii_lowercase());
        } else {
            out.push(character);
        }
    }
    match out.as_str() {
        "type" => "r#type".to_owned(),
        _ => out,
    }
}
