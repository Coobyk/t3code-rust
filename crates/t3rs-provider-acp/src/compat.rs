//! Normalization between ACP protocol generations.
//!
//! Consumers see one shape (the v1-style "compat" shape with v2 additions);
//! these functions translate v2 wire payloads into it and compat requests
//! into v2 wire payloads. Payloads stay `serde_json::Value` so fields this
//! client does not know survive untouched.

use serde_json::{json, Map, Value};

pub const PROTOCOL_VERSION: u64 = 2;

pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const AUTH_LOGIN: &str = "auth/login";
    pub const AUTH_LOGOUT: &str = "auth/logout";
    pub const PROVIDERS_LIST: &str = "providers/list";
    pub const PROVIDERS_SET: &str = "providers/set";
    pub const PROVIDERS_DISABLE: &str = "providers/disable";
    pub const SESSION_NEW: &str = "session/new";
    pub const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
    pub const SESSION_PROMPT: &str = "session/prompt";
    pub const SESSION_CANCEL: &str = "session/cancel";
    pub const SESSION_LIST: &str = "session/list";
    pub const SESSION_DELETE: &str = "session/delete";
    pub const SESSION_FORK: &str = "session/fork";
    pub const SESSION_RESUME: &str = "session/resume";
    pub const SESSION_CLOSE: &str = "session/close";
    // ACP v1 only.
    pub const V1_AUTHENTICATE: &str = "authenticate";
    pub const V1_LOGOUT: &str = "logout";
    pub const V1_SESSION_LOAD: &str = "session/load";
    pub const V1_SESSION_SET_MODEL: &str = "session/set_model";
    pub const V1_SESSION_SET_MODE: &str = "session/set_mode";
    // Client side.
    pub const SESSION_REQUEST_PERMISSION: &str = "session/request_permission";
    pub const SESSION_UPDATE: &str = "session/update";
    pub const MCP_CONNECT: &str = "mcp/connect";
    pub const MCP_MESSAGE: &str = "mcp/message";
    pub const MCP_DISCONNECT: &str = "mcp/disconnect";
    pub const ELICITATION_CREATE: &str = "elicitation/create";
    pub const ELICITATION_COMPLETE: &str = "elicitation/complete";
    pub const V1_SESSION_ELICITATION: &str = "session/elicitation";
    pub const V1_UNSTABLE_SESSION_ELICITATION: &str = "_session/elicitation";
    pub const V1_SESSION_ELICITATION_COMPLETE: &str = "session/elicitation/complete";
    pub const V1_FS_READ_TEXT_FILE: &str = "fs/read_text_file";
    pub const V1_FS_WRITE_TEXT_FILE: &str = "fs/write_text_file";
    pub const V1_TERMINAL_CREATE: &str = "terminal/create";
    pub const V1_TERMINAL_OUTPUT: &str = "terminal/output";
    pub const V1_TERMINAL_RELEASE: &str = "terminal/release";
    pub const V1_TERMINAL_WAIT_FOR_EXIT: &str = "terminal/wait_for_exit";
    pub const V1_TERMINAL_KILL: &str = "terminal/kill";
}

fn object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

/// `value != null` in the JavaScript sense: present and not JSON null.
pub fn present(value: Option<&Value>) -> bool {
    value.is_some_and(|value| !value.is_null())
}

fn copy_if_present(from: &Map<String, Value>, to: &mut Map<String, Value>, keys: &[&str]) {
    for key in keys {
        if let Some(value) = from.get(*key) {
            to.insert((*key).to_owned(), value.clone());
        }
    }
}

pub fn normalize_content_block(content: &Value) -> Value {
    match content.get("type").and_then(Value::as_str) {
        Some("text" | "image" | "audio" | "resource_link" | "resource") => content.clone(),
        other => json!({
            "type": "_t3_unknown",
            "originalType": other.unwrap_or("unknown"),
            "raw": content,
        }),
    }
}

pub fn normalize_tool_call_content(content: &Value) -> Value {
    match content.get("type").and_then(Value::as_str) {
        Some("content") => {
            let mut known = content.clone();
            if let Some(inner) = content.get("content") {
                known["content"] = normalize_content_block(inner);
            }
            known
        }
        Some("terminal" | "diff") => content.clone(),
        other => json!({
            "type": "_t3_unknown",
            "originalType": other.unwrap_or("unknown"),
            "raw": content,
        }),
    }
}

pub fn normalize_tool_call_update(update: &Value) -> Value {
    let mut normalized = Map::new();
    let Some(source) = object(update) else {
        return Value::Object(normalized);
    };
    copy_if_present(
        source,
        &mut normalized,
        &["toolCallId", "name", "title", "kind", "status"],
    );
    if let Some(content) = source.get("content") {
        let content = match content.as_array() {
            Some(entries) => {
                Value::Array(entries.iter().map(normalize_tool_call_content).collect())
            }
            None => Value::Null,
        };
        normalized.insert("content".to_owned(), content);
    }
    copy_if_present(
        source,
        &mut normalized,
        &["locations", "rawInput", "rawOutput", "_meta"],
    );
    Value::Object(normalized)
}

/// v2 names the option `configId`; the compat shape calls it `id`. Options
/// of a type this client does not know are dropped.
pub fn normalize_config_option(option: &Value) -> Option<Value> {
    let source = object(option)?;
    let kind = source.get("type").and_then(Value::as_str)?;
    if kind != "boolean" && kind != "select" {
        return None;
    }
    let mut normalized = Map::new();
    normalized.insert("type".to_owned(), json!(kind));
    normalized.insert(
        "id".to_owned(),
        source.get("configId").cloned().unwrap_or(Value::Null),
    );
    copy_if_present(source, &mut normalized, &["name", "currentValue"]);
    if kind == "select" {
        copy_if_present(source, &mut normalized, &["options"]);
    }
    copy_if_present(
        source,
        &mut normalized,
        &["description", "category", "_meta"],
    );
    Some(Value::Object(normalized))
}

pub fn normalize_config_options(options: Option<&Value>) -> Option<Value> {
    let options = options?.as_array()?;
    Some(Value::Array(
        options.iter().filter_map(normalize_config_option).collect(),
    ))
}

/// A notice is only a notice when it is well formed.
fn decode_notice_update(update: &Value) -> Option<Value> {
    let source = object(update)?;
    if source.get("sessionUpdate")?.as_str()? != "notice" {
        return None;
    }
    let severity = source.get("severity")?.as_str()?;
    let title = source
        .get("title")?
        .as_str()
        .filter(|title| !title.is_empty())?;
    let mut notice = Map::new();
    notice.insert("sessionUpdate".to_owned(), json!("notice"));
    notice.insert("severity".to_owned(), json!(severity));
    notice.insert("title".to_owned(), json!(title));
    match source.get("description") {
        None => {}
        Some(description) if description.is_null() || description.is_string() => {
            notice.insert("description".to_owned(), description.clone());
        }
        Some(_) => return None,
    }
    match source.get("_meta") {
        None => {}
        Some(meta) if meta.is_null() || meta.is_object() => {
            notice.insert("_meta".to_owned(), meta.clone());
        }
        Some(_) => return None,
    }
    Some(Value::Object(notice))
}

fn unknown_update(original: &str, raw: &Value) -> Value {
    json!({ "sessionUpdate": "_t3_unknown", "originalSessionUpdate": original, "raw": raw })
}

fn notification_base(notification: &Value) -> Map<String, Value> {
    let mut base = Map::new();
    if let Some(source) = object(notification) {
        copy_if_present(source, &mut base, &["sessionId", "_meta"]);
    }
    base
}

fn with_update(mut base: Map<String, Value>, update: Value) -> Value {
    base.insert("update".to_owned(), update);
    Value::Object(base)
}

/// Normalizes an ACP v2 `session/update` notification.
pub fn normalize_session_update(notification: &Value) -> Value {
    let base = notification_base(notification);
    let update = notification.get("update").cloned().unwrap_or(Value::Null);
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    match kind.as_str() {
        "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
            let mut known = update.clone();
            known["content"] =
                normalize_content_block(update.get("content").unwrap_or(&Value::Null));
            with_update(base, known)
        }
        "user_message" | "agent_message" | "agent_thought" => {
            let mut known = update.clone();
            if let Some(content) = update.get("content") {
                known["content"] = match content.as_array() {
                    Some(blocks) => {
                        Value::Array(blocks.iter().map(normalize_content_block).collect())
                    }
                    None => Value::Null,
                };
            }
            with_update(base, known)
        }
        "tool_call_update" => {
            let mut normalized = normalize_tool_call_update(&update);
            normalized["sessionUpdate"] = json!("tool_call_update");
            with_update(base, normalized)
        }
        "tool_call_content_chunk" => {
            let mut normalized = json!({
                "sessionUpdate": "tool_call_content_chunk",
                "toolCallId": update.get("toolCallId").cloned().unwrap_or(Value::Null),
                "content": normalize_tool_call_content(update.get("content").unwrap_or(&Value::Null)),
            });
            if let Some(meta) = update.get("_meta") {
                normalized["_meta"] = meta.clone();
            }
            with_update(base, normalized)
        }
        "config_option_update" => {
            let mut normalized = json!({
                "sessionUpdate": "config_option_update",
                "configOptions": normalize_config_options(update.get("configOptions")).unwrap_or(json!([])),
            });
            if let Some(meta) = update.get("_meta") {
                normalized["_meta"] = meta.clone();
            }
            with_update(base, normalized)
        }
        "state_update"
        | "terminal_update"
        | "terminal_output_chunk"
        | "plan_update"
        | "plan_removed"
        | "session_info_update"
        | "usage_update"
        | "compaction_update"
        | "compaction_summary_chunk" => with_update(base, update),
        "available_commands_update" => {
            let mut known = update.clone();
            let commands = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .map(|commands| {
                    commands
                        .iter()
                        .map(|command| {
                            let mut command = command.clone();
                            let is_text = command
                                .get("input")
                                .and_then(|input| input.get("type"))
                                .and_then(Value::as_str)
                                == Some("text");
                            if !is_text && command.is_object() {
                                command["input"] = Value::Null;
                            }
                            command
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            known["availableCommands"] = Value::Array(commands);
            with_update(base, known)
        }
        other => match decode_notice_update(&update) {
            Some(notice) => with_update(base, notice),
            None => with_update(base, unknown_update(other, &update)),
        },
    }
}

/// Normalizes an ACP v1 `session/update` notification.
pub fn normalize_v1_session_update(notification: &Value) -> Value {
    let mut normalized = notification.clone();
    let Some(update) = notification.get("update") else {
        return normalized;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        // v1 passes unknown updates through raw, so a malformed notice must not reach consumers as one.
        "notice" => {
            normalized["update"] =
                decode_notice_update(update).unwrap_or_else(|| unknown_update("notice", update));
        }
        // v1 defines a null tool name as unchanged; v2 consumers read null as a clear.
        "tool_call" | "tool_call_update" if update.get("name").is_some_and(Value::is_null) => {
            if let Some(update) = normalized["update"].as_object_mut() {
                update.remove("name");
            }
        }
        "available_commands_update" => {
            let commands = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .map(|commands| {
                    commands
                        .iter()
                        .map(|command| {
                            let mut command = command.clone();
                            let Some(fields) = command.as_object_mut() else {
                                return command;
                            };
                            match fields.remove("input") {
                                Some(input) if !input.is_null() => {
                                    let hint = input.get("hint").cloned().unwrap_or(Value::Null);
                                    fields.insert(
                                        "input".to_owned(),
                                        json!({ "type": "text", "hint": hint }),
                                    );
                                }
                                _ => {}
                            }
                            command
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            normalized["update"]["availableCommands"] = Value::Array(commands);
        }
        _ => {}
    }
    normalized
}

pub fn to_v2_mcp_server(server: &Value) -> Value {
    if server.get("type").is_some() {
        return server.clone();
    }
    let mut stdio = Map::new();
    stdio.insert("type".to_owned(), json!("stdio"));
    if let Some(source) = object(server) {
        copy_if_present(
            source,
            &mut stdio,
            &["name", "command", "args", "env", "_meta"],
        );
    }
    Value::Object(stdio)
}

fn map_mcp_servers(request: &mut Value) {
    if let Some(servers) = request.get("mcpServers").and_then(Value::as_array) {
        let servers = servers.iter().map(to_v2_mcp_server).collect();
        request["mcpServers"] = Value::Array(servers);
    }
}

pub fn to_v2_resume_request(request: &Value, replay_from: Option<Value>) -> Value {
    let mut request = request.clone();
    map_mcp_servers(&mut request);
    match replay_from {
        Some(replay_from) if !replay_from.is_null() => request["replayFrom"] = replay_from,
        _ => {
            if let Some(fields) = request.as_object_mut() {
                fields.remove("replayFrom");
            }
        }
    }
    request
}

pub fn to_v2_session_request(request: &Value) -> Value {
    let mut request = request.clone();
    map_mcp_servers(&mut request);
    request
}

/// The v2 initialize request, carrying the v1 fields too so one request
/// negotiates with agents of either generation.
pub fn to_negotiating_initialize_request(request: &Value) -> Value {
    let capabilities = request.get("clientCapabilities");
    let mut v2_capabilities = Map::new();
    if capabilities
        .and_then(|c| c.pointer("/auth/terminal"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        v2_capabilities.insert("auth".to_owned(), json!({ "terminal": {} }));
    }
    if let Some(elicitation) = capabilities
        .and_then(|c| c.get("elicitation"))
        .filter(|v| !v.is_null())
    {
        v2_capabilities.insert("elicitation".to_owned(), elicitation.clone());
    }
    if let Some(meta) = capabilities.and_then(|c| c.get("_meta")) {
        v2_capabilities.insert("_meta".to_owned(), meta.clone());
    }
    let client_info = request.get("clientInfo").filter(|info| !info.is_null());
    let mut negotiated = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "info": client_info.cloned().unwrap_or_else(|| json!({ "name": "t3-code", "version": "unknown" })),
        "capabilities": v2_capabilities,
        "clientCapabilities": capabilities.cloned().unwrap_or_else(|| json!({})),
    });
    if let Some(meta) = request.get("_meta") {
        negotiated["_meta"] = meta.clone();
    }
    if let Some(info) = request.get("clientInfo") {
        negotiated["clientInfo"] = info.clone();
    }
    negotiated
}

/// ACP v1 protocolVersion values were not generation identifiers in every
/// shipped agent, so the response shape decides: only v2 answers with `info`.
pub fn is_v2_initialize_response(response: &Value) -> bool {
    response.get("info").is_some()
}

fn normalize_auth_method(method: &Value) -> Option<Value> {
    let source = object(method)?;
    let mut base = Map::new();
    base.insert(
        "id".to_owned(),
        source.get("methodId").cloned().unwrap_or(Value::Null),
    );
    copy_if_present(source, &mut base, &["name", "description", "_meta"]);
    match source.get("type").and_then(Value::as_str) {
        Some("env_var") => {
            let vars = source.get("vars")?.as_array()?;
            let mut normalized_vars = Vec::with_capacity(vars.len());
            for variable in vars {
                let name = variable.get("name").and_then(Value::as_str);
                let Some(name) = name else {
                    // A malformed env_var method is not agent or terminal auth either.
                    return None;
                };
                let mut entry = json!({ "name": name });
                if let Some(label) = variable.get("label").and_then(Value::as_str) {
                    entry["label"] = json!(label);
                }
                normalized_vars.push(entry);
            }
            base.insert("type".to_owned(), json!("env_var"));
            base.insert("vars".to_owned(), Value::Array(normalized_vars));
            if let Some(link) = source.get("link").and_then(Value::as_str) {
                base.insert("link".to_owned(), json!(link));
            }
            Some(Value::Object(base))
        }
        Some("agent") => {
            base.insert("type".to_owned(), json!("agent"));
            Some(Value::Object(base))
        }
        Some("terminal") => {
            base.insert("type".to_owned(), json!("terminal"));
            if let Some(args) = source.get("args").and_then(Value::as_array) {
                let args = args
                    .iter()
                    .filter(|argument| argument.is_string())
                    .cloned()
                    .collect();
                base.insert("args".to_owned(), Value::Array(args));
            }
            if let Some(env) = source.get("env").and_then(Value::as_array) {
                let mut variables = Map::new();
                for variable in env {
                    if let Some(name) = variable.get("name").and_then(Value::as_str) {
                        variables.insert(
                            name.to_owned(),
                            variable.get("value").cloned().unwrap_or(Value::Null),
                        );
                    }
                }
                base.insert("env".to_owned(), Value::Object(variables));
            }
            Some(Value::Object(base))
        }
        _ => None,
    }
}

/// Translates a v2 initialize response into the compat capability shape.
pub fn normalize_initialize_response(response: &Value) -> Value {
    let session = response
        .pointer("/capabilities/session")
        .filter(|session| !session.is_null());
    let prompt = session.and_then(|session| session.get("prompt"));
    let mcp = session.and_then(|session| session.get("mcp"));
    let has =
        |parent: Option<&Value>, key: &str| present(parent.and_then(|parent| parent.get(key)));
    let mut capabilities = json!({
        "loadSession": session.is_some(),
        "promptCapabilities": {
            "image": has(prompt, "image"),
            "audio": has(prompt, "audio"),
            "embeddedContext": has(prompt, "embeddedContext"),
        },
        "mcpCapabilities": {
            "stdio": has(mcp, "stdio"),
            "http": has(mcp, "http"),
            "acp": has(mcp, "acp"),
        },
    });
    if session.is_some() {
        let mut session_capabilities = json!({ "list": {}, "resume": {}, "close": {} });
        for key in ["delete", "fork", "additionalDirectories"] {
            if has(session, key) {
                session_capabilities[key] = json!({});
            }
        }
        capabilities["sessionCapabilities"] = session_capabilities;
    }
    if present(response.pointer("/capabilities/providers")) {
        capabilities["providers"] = json!({});
    }
    let auth_methods = response.get("authMethods").and_then(Value::as_array);
    if auth_methods.is_some_and(|methods| !methods.is_empty()) {
        capabilities["auth"] = json!({ "logout": {} });
    }
    let mut normalized = json!({
        "protocolVersion": response.get("protocolVersion").cloned().unwrap_or(Value::Null),
        "agentInfo": response.get("info").cloned().unwrap_or(Value::Null),
        "agentCapabilities": capabilities,
    });
    if let Some(methods) = auth_methods {
        normalized["authMethods"] =
            Value::Array(methods.iter().filter_map(normalize_auth_method).collect());
    }
    if let Some(meta) = response.get("_meta") {
        normalized["_meta"] = meta.clone();
    }
    normalized
}

pub fn normalize_v2_session_setup_response(response: &Value) -> Value {
    let mut normalized = Map::new();
    if let Some(session_id) = response.get("sessionId") {
        normalized.insert("sessionId".to_owned(), session_id.clone());
    }
    if let Some(options) = normalize_config_options(response.get("configOptions")) {
        normalized.insert("configOptions".to_owned(), options);
    }
    if let Some(meta) = response.get("_meta") {
        normalized.insert("_meta".to_owned(), meta.clone());
    }
    Value::Object(normalized)
}

/// v2 permission requests name a subject; the compat shape always has a tool call.
pub fn normalize_permission_request(request: &Value, request_identity: &str) -> Value {
    let subject = request.get("subject");
    let subject_type = subject
        .and_then(|subject| subject.get("type"))
        .and_then(Value::as_str);
    let tool_call = match (
        subject_type,
        subject.and_then(|subject| subject.get("toolCall")),
    ) {
        (Some("tool_call"), Some(tool_call)) => normalize_tool_call_update(tool_call),
        _ => {
            let command_id = subject
                .filter(|_| subject_type == Some("command"))
                .and_then(|subject| subject.get("toolCallId"))
                .and_then(Value::as_str);
            json!({
                "toolCallId": command_id.unwrap_or(request_identity),
                "title": request.get("title").cloned().unwrap_or(Value::Null),
                "kind": if subject_type == Some("command") { "execute" } else { "other" },
            })
        }
    };
    let mut normalized = Map::new();
    if let Some(source) = object(request) {
        copy_if_present(
            source,
            &mut normalized,
            &["sessionId", "title", "description", "subject"],
        );
        normalized.insert("toolCall".to_owned(), tool_call);
        copy_if_present(source, &mut normalized, &["options", "_meta"]);
    }
    Value::Object(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_initialize_response_maps_capabilities() {
        let response = json!({
            "protocolVersion": 2,
            "info": { "name": "agent", "version": "1" },
            "capabilities": {
                "session": { "prompt": { "image": {} }, "mcp": { "http": {}, "acp": null }, "fork": {} },
                "providers": {},
            },
            "authMethods": [
                { "methodId": "oauth", "name": "OAuth", "type": "agent" },
                { "methodId": "key", "name": "Key", "type": "env_var", "vars": [{ "name": "API_KEY", "label": 3 }] },
                { "methodId": "bad", "name": "Bad", "type": "env_var", "vars": [{}] },
                { "methodId": "term", "name": "Term", "type": "terminal", "args": ["login", 1], "env": [{ "name": "A", "value": "b" }] },
                { "methodId": "weird", "name": "Weird", "type": "browser" },
            ],
        });
        assert!(is_v2_initialize_response(&response));
        let normalized = normalize_initialize_response(&response);
        assert_eq!(normalized["agentInfo"]["name"], "agent");
        let capabilities = &normalized["agentCapabilities"];
        assert_eq!(capabilities["loadSession"], true);
        assert_eq!(
            capabilities["promptCapabilities"],
            json!({"image": true, "audio": false, "embeddedContext": false})
        );
        assert_eq!(
            capabilities["mcpCapabilities"],
            json!({"stdio": false, "http": true, "acp": false})
        );
        assert_eq!(
            capabilities["sessionCapabilities"],
            json!({"list": {}, "resume": {}, "close": {}, "fork": {}})
        );
        assert_eq!(capabilities["providers"], json!({}));
        assert_eq!(capabilities["auth"], json!({"logout": {}}));
        assert_eq!(
            normalized["authMethods"],
            json!([
                { "id": "oauth", "name": "OAuth", "type": "agent" },
                { "id": "key", "name": "Key", "type": "env_var", "vars": [{ "name": "API_KEY" }] },
                { "id": "term", "name": "Term", "type": "terminal", "args": ["login"], "env": { "A": "b" } },
            ])
        );
    }

    #[test]
    fn v2_initialize_without_session_has_no_session_capabilities() {
        let normalized = normalize_initialize_response(&json!({"protocolVersion": 2, "info": {}}));
        assert_eq!(normalized["agentCapabilities"]["loadSession"], false);
        assert!(normalized["agentCapabilities"]
            .get("sessionCapabilities")
            .is_none());
        assert!(normalized.get("authMethods").is_none());
    }

    #[test]
    fn negotiating_request_carries_both_generations() {
        let request = json!({
            "protocolVersion": 2,
            "clientCapabilities": { "fs": { "readTextFile": false }, "auth": { "terminal": true } },
            "clientInfo": { "name": "t3", "version": "1" },
        });
        let negotiated = to_negotiating_initialize_request(&request);
        assert_eq!(negotiated["info"], request["clientInfo"]);
        assert_eq!(negotiated["clientInfo"], request["clientInfo"]);
        assert_eq!(
            negotiated["capabilities"],
            json!({"auth": {"terminal": {}}})
        );
        assert_eq!(
            negotiated["clientCapabilities"],
            request["clientCapabilities"]
        );
    }

    #[test]
    fn v2_updates_normalize() {
        let config = normalize_session_update(&json!({
            "sessionId": "s",
            "update": { "sessionUpdate": "config_option_update", "configOptions": [
                { "type": "select", "configId": "model", "name": "Model", "currentValue": "a", "options": [] },
                { "type": "slider", "configId": "x" },
            ]},
        }));
        assert_eq!(
            config["update"]["configOptions"],
            json!([
                { "type": "select", "id": "model", "name": "Model", "currentValue": "a", "options": [] },
            ])
        );
        let chunk = normalize_session_update(&json!({
            "sessionId": "s",
            "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "video" } },
        }));
        assert_eq!(chunk["update"]["content"]["type"], "_t3_unknown");
        assert_eq!(chunk["update"]["content"]["originalType"], "video");
        let unknown = normalize_session_update(
            &json!({"sessionId": "s", "update": {"sessionUpdate": "future"}}),
        );
        assert_eq!(unknown["update"]["sessionUpdate"], "_t3_unknown");
        assert_eq!(unknown["update"]["originalSessionUpdate"], "future");
        let notice = normalize_session_update(&json!({
            "sessionId": "s", "update": {"sessionUpdate": "notice", "severity": "warning", "title": "Heads up", "extra": 1},
        }));
        assert_eq!(
            notice["update"],
            json!({"sessionUpdate": "notice", "severity": "warning", "title": "Heads up"})
        );
    }

    #[test]
    fn v1_updates_normalize() {
        let malformed = normalize_v1_session_update(
            &json!({"sessionId": "s", "update": {"sessionUpdate": "notice", "title": ""}}),
        );
        assert_eq!(malformed["update"]["sessionUpdate"], "_t3_unknown");
        let tool = normalize_v1_session_update(&json!({
            "sessionId": "s", "update": {"sessionUpdate": "tool_call", "toolCallId": "t", "name": null, "title": "x"},
        }));
        assert!(tool["update"].get("name").is_none());
        let commands = normalize_v1_session_update(&json!({
            "sessionId": "s",
            "update": {"sessionUpdate": "available_commands_update", "availableCommands": [
                {"name": "a", "input": {"hint": "h"}}, {"name": "b", "input": null},
            ]},
        }));
        assert_eq!(
            commands["update"]["availableCommands"],
            json!([
                {"name": "a", "input": {"type": "text", "hint": "h"}}, {"name": "b"},
            ])
        );
    }

    #[test]
    fn permission_request_without_tool_call_synthesizes_one() {
        let command = normalize_permission_request(
            &json!({"sessionId": "s", "title": "Run ls", "subject": {"type": "command", "toolCallId": "tc"}, "options": []}),
            "req-1",
        );
        assert_eq!(
            command["toolCall"],
            json!({"toolCallId": "tc", "title": "Run ls", "kind": "execute"})
        );
        let other = normalize_permission_request(
            &json!({"sessionId": "s", "title": "Do it", "options": []}),
            "req-2",
        );
        assert_eq!(
            other["toolCall"],
            json!({"toolCallId": "req-2", "title": "Do it", "kind": "other"})
        );
    }

    #[test]
    fn stdio_servers_gain_a_type_for_v2() {
        let request = to_v2_resume_request(
            &json!({"sessionId": "s", "cwd": "/w", "mcpServers": [{"name": "a", "command": "x"}, {"type": "http", "name": "b", "url": "u"}]}),
            Some(json!({"type": "start"})),
        );
        assert_eq!(
            request["mcpServers"][0],
            json!({"type": "stdio", "name": "a", "command": "x"})
        );
        assert_eq!(request["mcpServers"][1]["type"], "http");
        assert_eq!(request["replayFrom"], json!({"type": "start"}));
    }
}
