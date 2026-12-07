//! What a person needs to judge an ACP tool permission, in the shared
//! `details` keys clients already render for Codex and Claude approvals.

use serde_json::{json, Map, Value};

use crate::external_command::bounded_text;

/// Argument names per meaning. They are the agents' own: agy writes
/// PascalCase (`CommandLine`), OpenCode `workdir`.
const COMMAND_KEYS: [&str; 3] = ["command", "cmd", "CommandLine"];
const CWD_KEYS: [&str; 4] = ["cwd", "Cwd", "workdir", "working_directory"];
const DESCRIPTION_KEYS: [&str; 2] = ["description", "toolSummary"];
const PATH_KEYS: [&str; 8] = [
    "file_path",
    "filePath",
    "TargetFile",
    "AbsolutePath",
    "notebook_path",
    "path",
    "Path",
    "DirectoryPath",
];
const MAX_INPUT_PREVIEW_BYTES: usize = 4 * 1024;

/// The request's `toolCall` as sent, plus `tool_name`, `command`, `cwd`,
/// `description`, `paths` and `inputPreview` (`inputTruncated` when cut) where
/// known. `known` is the normalized tool call streamed earlier under the same
/// id: agents may send a request that carries nothing but that id.
pub(super) fn permission_details(tool_call: &Value, known: Option<&Value>) -> Value {
    let known = known.unwrap_or(&Value::Null);
    let kind = text(tool_call, &["kind"]);
    let title = text(tool_call, &["title"]).or_else(|| text(known, &["title"]));
    let input = [tool_call.get("rawInput"), known.get("arguments")]
        .into_iter()
        .flatten()
        .find(|input| !is_empty(input))
        .unwrap_or(&Value::Null);

    // Only a shell tool's `command` is a command line. Other tools use the
    // same argument name for something else, or run it somewhere else.
    let command_key = matches!(kind, None | Some("execute"))
        .then(|| {
            COMMAND_KEYS
                .into_iter()
                .find(|key| is_command(&input[*key]))
        })
        .flatten();
    let command = command_key.map(|key| &input[key]);
    let is_shown_command = |value: &str| command.and_then(Value::as_str) == Some(value);

    let tool = tool_call
        .pointer("/_meta/cognition.ai~1inferenceToolName")
        .and_then(Value::as_str)
        .or_else(|| text(tool_call, &["name"]))
        .or_else(|| text(known, &["toolName"]))
        .or(title)
        .or_else(|| kind.filter(|kind| *kind != "other"))
        .filter(|tool| !is_shown_command(tool));
    let description = text(input, &DESCRIPTION_KEYS)
        .or(title)
        .filter(|description| Some(*description) != tool && !is_shown_command(description));
    let paths = paths(tool_call, input);

    let preview = match kind {
        Some("execute") if command.is_some() => None,
        Some("read" | "edit") if !paths.is_empty() => None,
        _ => input_preview(tool_call, input, command_key, title),
    };

    let mut details = tool_call.clone();
    if !details.is_object() {
        details = json!({});
    }
    if let Some(tool) = tool {
        details["tool_name"] = json!(tool);
    }
    if let Some(command) = command {
        details["command"] = command.clone();
    }
    if let Some(cwd) = text(input, &CWD_KEYS) {
        details["cwd"] = json!(cwd);
    }
    if let Some(description) = description {
        details["description"] = json!(description);
    }
    if !paths.is_empty() {
        details["paths"] = json!(paths);
    }
    if let Some(preview) = preview {
        if preview.len() > MAX_INPUT_PREVIEW_BYTES {
            details["inputTruncated"] = json!(true);
        }
        details["inputPreview"] = json!(bounded_text(preview.as_bytes(), MAX_INPUT_PREVIEW_BYTES));
    }
    details
}

fn text<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| value.get(key)?.as_str())
        .find(|text| !text.trim().is_empty())
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(object) => object.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::String(text) => text.trim().is_empty(),
        _ => false,
    }
}

/// A command line, or an argv.
fn is_command(value: &Value) -> bool {
    !is_empty(value)
        && (value.is_string()
            || value
                .as_array()
                .is_some_and(|argv| argv.iter().all(Value::is_string)))
}

/// The files a call names: its locations, else its diffs, else its arguments.
fn paths(tool_call: &Value, input: &Value) -> Vec<String> {
    for key in ["locations", "content"] {
        let mut paths: Vec<String> = Vec::new();
        for item in tool_call[key].as_array().into_iter().flatten() {
            if let Some(path) = text(item, &["path"]) {
                if !paths.iter().any(|known| known == path) {
                    paths.push(path.to_owned());
                }
            }
        }
        if !paths.is_empty() {
            return paths;
        }
    }
    text(input, &PATH_KEYS)
        .map(str::to_owned)
        .into_iter()
        .collect()
}

/// The arguments the other keys do not already show, or the text the agent
/// wrote about the call when it sent no arguments.
fn input_preview(
    tool_call: &Value,
    input: &Value,
    command_key: Option<&str>,
    title: Option<&str>,
) -> Option<String> {
    if is_empty(input) {
        let content = super::acp_tool_output_text(tool_call)?;
        let content = title
            .and_then(|title| content.strip_prefix(title))
            .unwrap_or(&content)
            .trim();
        return (!content.is_empty()).then(|| content.to_owned());
    }
    let Some(object) = input.as_object() else {
        return Some(match input.as_str() {
            Some(text) => text.to_owned(),
            None => input.to_string(),
        });
    };
    let shown = [
        command_key,
        shown_key(input, &CWD_KEYS),
        shown_key(input, &DESCRIPTION_KEYS),
    ];
    let rest: Map<String, Value> = object
        .iter()
        .filter(|(key, _)| !shown.contains(&Some(key.as_str())))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if rest.is_empty() {
        return None;
    }
    Some(format!("{:#}", Value::Object(rest)))
}

/// The key `text` reads.
fn shown_key<'a>(input: &Value, keys: &[&'a str]) -> Option<&'a str> {
    keys.iter()
        .copied()
        .find(|key| text(input, &[key]).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_command_shows_its_command_line_and_summary() {
        // agy 1.5.25 capture.
        let details = permission_details(
            &json!({"toolCallId": "call_1", "name": "run_command", "status": "pending",
                "kind": "execute", "title": "touch a.txt", "rawInput": {
                    "CommandLine": "touch a.txt", "Cwd": "/repo/sub", "WaitMsBeforeAsync": 5000,
                    "toolSummary": "Create a.txt via touch"}}),
            None,
        );
        assert_eq!(details["tool_name"], "run_command");
        assert_eq!(details["command"], "touch a.txt");
        assert_eq!(details["cwd"], "/repo/sub");
        assert_eq!(details["description"], "Create a.txt via touch");
        assert!(details.get("inputPreview").is_none());
        // The request itself is kept.
        assert_eq!(details["toolCallId"], "call_1");
        assert_eq!(details["rawInput"]["WaitMsBeforeAsync"], 5000);
    }

    #[test]
    fn agy_file_write_shows_its_path() {
        let details = permission_details(
            &json!({"toolCallId": "call_2", "name": "write_file", "kind": "edit",
                "title": "File b.txt", "locations": [{"path": "/repo/b.txt"}],
                "rawInput": {"Content": "hello", "Path": "/repo/b.txt"},
                "content": [{"type": "diff", "path": "/repo/b.txt", "newText": "hello"}]}),
            None,
        );
        assert_eq!(details["tool_name"], "write_file");
        assert_eq!(details["description"], "File b.txt");
        assert_eq!(details["paths"], json!(["/repo/b.txt"]));
        assert!(details.get("command").is_none());
        assert!(details.get("inputPreview").is_none());
    }

    #[test]
    fn other_tools_show_all_arguments_even_one_named_command() {
        let details = permission_details(
            &json!({"toolCallId": "call_3", "name": "mcp_box_exec", "kind": "other",
                "title": "mcp_box_exec", "rawInput": {"command": "rm -rf /data", "host": "prod"}}),
            None,
        );
        assert_eq!(details["tool_name"], "mcp_box_exec");
        assert!(details.get("command").is_none());
        assert!(details.get("description").is_none());
        let preview: Value =
            serde_json::from_str(details["inputPreview"].as_str().unwrap()).unwrap();
        assert_eq!(preview, json!({"command": "rm -rf /data", "host": "prod"}));
    }

    #[test]
    fn a_request_with_only_an_id_uses_the_streamed_call() {
        let known = json!({"toolCallId": "call_4", "toolName": "bash", "title": "bash",
            "arguments": {"command": "ls", "timeout": 5}});
        let details = permission_details(&json!({"toolCallId": "call_4"}), Some(&known));
        assert_eq!(details["tool_name"], "bash");
        assert_eq!(details["command"], "ls");
        // Without a kind, the arguments next to the command stay visible.
        assert_eq!(details["inputPreview"], "{\n  \"timeout\": 5\n}");

        let bare = json!({"toolCallId": "call_5"});
        assert_eq!(permission_details(&bare, None), bare);
    }

    #[test]
    fn a_title_repeating_the_command_is_not_a_tool_name() {
        let details = permission_details(
            &json!({"toolCallId": "call_1", "title": "echo hi", "kind": "execute",
                "rawInput": {"command": "echo hi"}}),
            None,
        );
        assert_eq!(details["command"], "echo hi");
        assert!(details.get("tool_name").is_none());
        assert!(details.get("description").is_none());
    }

    #[test]
    fn a_long_command_is_whole_and_a_long_preview_is_marked_cut() {
        let long = "é".repeat(MAX_INPUT_PREVIEW_BYTES);
        let command = permission_details(
            &json!({"toolCallId": "c", "kind": "execute", "rawInput": {"command": long}}),
            None,
        );
        assert_eq!(command["command"], json!(long));
        let other = permission_details(
            &json!({"toolCallId": "c", "kind": "other", "rawInput": {"query": long}}),
            None,
        );
        assert_eq!(other["inputTruncated"], true);
        assert!(other["inputPreview"].as_str().unwrap().len() <= MAX_INPUT_PREVIEW_BYTES);
    }
}
