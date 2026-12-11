//! The Rust planner replays the TypeScript planner's recorded calls (`fixtures/planner.json`,
//! written by `pnpm --filter @strangecyan/vignette planner-fixtures` from the OBS tests): the same
//! input must give the same plan, operation for operation, or the same problems.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};
use vignette_obs::ObsInput;
use vignette_obs::json::JsonObject;
use vignette_obs::model::ObservedState;
use vignette_obs::plan::{PlannerInput, plan};
use vignette_obs::stream::Snapshot;

#[derive(Deserialize)]
struct RecordedInput {
    kind: String,
    settings: JsonObject,
    #[serde(default)]
    audio: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Call {
    desired: Snapshot,
    observed: ObservedState,
    inputs: HashMap<String, RecordedInput>,
    settled_active_scene: Option<String>,
    result: Value,
}

/// The differences between two JSON values, numbers compared by value and objects by key.
fn differences(expected: &Value, actual: &Value, path: &str, found: &mut Vec<String>) {
    match (expected, actual) {
        (Value::Number(expected), Value::Number(actual)) => {
            if expected.as_f64() != actual.as_f64() {
                found.push(format!("{path}: expected {expected}, got {actual}"));
            }
        }
        (Value::Array(expected), Value::Array(actual)) => {
            if expected.len() != actual.len() {
                found.push(format!("{path}: expected {} entries, got {}", expected.len(), actual.len()));
                return;
            }
            for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
                differences(expected, actual, &format!("{path}[{index}]"), found);
            }
        }
        (Value::Object(expected), Value::Object(actual)) => {
            for key in expected.keys().chain(actual.keys().filter(|key| !expected.contains_key(*key))) {
                let expected = expected.get(key).unwrap_or(&Value::Null);
                let actual = actual.get(key).unwrap_or(&Value::Null);
                differences(expected, actual, &format!("{path}.{key}"), found);
            }
        }
        (expected, actual) if expected != actual => found.push(format!("{path}: expected {expected}, got {actual}")),
        _ => {}
    }
}

#[test]
fn the_rust_planner_plans_as_the_typescript_planner_does() {
    let calls: Vec<Call> =
        serde_json::from_str(include_str!("fixtures/planner.json")).expect("fixtures/planner.json decodes");
    assert!(calls.len() > 100, "the recording holds the OBS tests' planner calls");
    let mut failures = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        let inputs: HashMap<String, ObsInput> = call
            .inputs
            .iter()
            .map(|(id, input)| {
                (
                    id.clone(),
                    ObsInput { kind: input.kind.clone(), settings: input.settings.clone(), audio: input.audio },
                )
            })
            .collect();
        let result = plan(PlannerInput {
            desired: &call.desired,
            observed: &call.observed,
            inputs: &inputs,
            settled_active_scene: call.settled_active_scene.as_deref(),
            program: true,
        });
        let actual = match result {
            Ok(plan) => json!({ "ok": true, "plan": plan }),
            Err(problems) => json!({ "ok": false, "problems": problems }),
        };
        let mut found = Vec::new();
        differences(&call.result, &actual, "result", &mut found);
        if !found.is_empty() {
            failures.push(format!("call {index}:\n  {}", found.join("\n  ")));
        }
    }
    assert!(failures.is_empty(), "{} of {} calls differ:\n{}", failures.len(), calls.len(), failures.join("\n"));
}
