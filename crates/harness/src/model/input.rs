//! Adapt a request view without changing saved messages or tool associations.
use std::borrow::Cow;
use std::collections::HashMap;

use aros_protocol::{ContentBlock, Message, MessageRole, ModelConfig, RunSpec, ToolCall};
use serde_json::{json, Value};
mod worksheet;

pub(crate) fn excludes_images(model: &ModelConfig) -> bool {
    excludes(model, "image")
}

fn excludes(model: &ModelConfig, modality: &str) -> bool {
    model.capabilities.as_ref().is_some_and(|caps|
        caps.unsupported_input_modalities.as_ref()
            .is_some_and(|modalities| modalities.iter().any(|value| value == modality))
        || caps.input_modalities.as_ref()
            .is_some_and(|modalities| !modalities.iter().any(|value| value == modality)))
}

fn native_image(value: &Value) -> bool {
    matches!(value.get("type").and_then(Value::as_str),
        Some("image" | "image_url" | "input_image"))
        || value.get("image").is_some_and(Value::is_object)
        || ["inlineData", "fileData"].iter().any(|field|
            value.get(field).and_then(|data| data.get("mimeType"))
                .and_then(Value::as_str).is_some_and(|mime| mime.starts_with("image/")))
}

fn contains_native_image(value: &Value) -> bool {
    if native_image(value) {
        return true;
    }
    if let Some(values) = value.as_array() {
        return values.iter().any(contains_native_image);
    }
    value.get("images").and_then(Value::as_array).is_some_and(|images| !images.is_empty())
        || ["content", "parts", "output"].iter().any(|field|
            value.get(field).is_some_and(contains_native_image))
}

pub(crate) fn contains_images(messages: &[Message]) -> bool {
    messages.iter().any(|message| message.content.iter().any(|block| match block {
        ContentBlock::Image { .. } => true,
        ContentBlock::File { source } => source.media_type.starts_with("image/"),
        ContentBlock::Native { data, .. } => contains_native_image(data),
        _ => false,
    }) || message.provider_extensions.get("images").and_then(Value::as_array)
        .is_some_and(|images| !images.is_empty())
        || message.provider_extensions.get("response_output").is_some_and(contains_native_image))
}

fn reference(position: &str, uri: Option<&str>) -> String {
    match uri.filter(|uri| !uri.is_empty() && !uri.starts_with("data:")) {
        Some(uri) => format!("[Image input unsupported; source: {uri}]"),
        None => format!("[Image input unsupported; original {position}]"),
    }
}

fn native_uri(value: &Value) -> Option<&str> {
    ["/image_url/url", "/image_url", "/source/url", "/source/uri",
        "/fileData/fileUri", "/image/source/s3Location/uri"].iter()
        .find_map(|path| value.pointer(path).and_then(Value::as_str))
}

fn native_text(provider: &str, role: &MessageRole, text: &str) -> Value {
    match provider {
        "gemini" | "vertex_gemini" | "bedrock_converse" => json!({"text":text}),
        "openai_responses" | "azure_responses" => json!({"type":
            if role == &MessageRole::Assistant { "output_text" } else { "input_text" }, "text":text}),
        _ => json!({"type":"text","text":text}),
    }
}

fn project_native(value: &mut Value, provider: &str, role: &MessageRole, text: &str) {
    if native_image(value) {
        *value = native_text(provider, role, text);
        return;
    }
    if let Some(values) = value.as_array_mut() {
        for value in values {
            project_native(value, provider, role, text);
        }
        return;
    }
    let Some(fields) = value.as_object_mut() else { return };
    let role = match fields.get("role").and_then(Value::as_str) {
        Some("assistant") => &MessageRole::Assistant,
        _ => role,
    };
    if fields.get("images").and_then(Value::as_array).is_some_and(|images| !images.is_empty()) {
        fields.remove("images");
        let content = fields.entry("content").or_insert(json!(""));
        if let Some(previous) = content.as_str() {
            *content = json!(format!("{previous}\n{text}"));
        } else if let Some(parts) = content.as_array_mut() {
            parts.push(native_text(provider, role, text));
        }
    }
    for field in ["content", "parts", "output"] {
        if let Some(value) = fields.get_mut(field) {
            project_native(value, provider, role, text);
        }
    }
}

pub(super) fn reads_preview(call: &ToolCall) -> bool {
    matches!(call.name.as_str(), "read" | "image" | "read_image")
        || call.name == "files" && call.arguments["action"] == "read_pdf"
}

pub(super) fn request_view<'a>(spec: &RunSpec, messages: &'a [Message]) -> Cow<'a, [Message]> {
    let projected = project(&spec.model, messages);
    let messages = projected.as_ref();
    let mut result = Vec::new();
    let mut previews = HashMap::new();
    let mut batch = 0;
    let mut calls = &[][..];
    for (index, message) in messages.iter().enumerate() {
        if message.role == MessageRole::Assistant {
            calls = message.tool_calls.as_slice();
            if !calls.is_empty() { batch += 1; }
        }
        if message.role != MessageRole::Tool { continue; }
        if let Some(document) = worksheet::render(spec, calls, message) {
            result.extend_from_slice(&messages[result.len()..index]);
            result.push(document);
            continue;
        }
        if !message.content.iter().any(|b| matches!(b, ContentBlock::Image { .. })) {
            continue;
        }
        let Some(id) = message.tool_call_id.as_ref() else { continue };
        let Some(position) = calls.iter().position(|call| &call.tool_call_id == id && reads_preview(call)) else { continue };
        // Both forms exist in retained, immutable tool messages.
        let can_reference = message.provider_extensions.get("aros")
            .is_some_and(|v| v["read_preview"] == true || v["file_preview"] == true);
        let mut image = 0;
        let mut omitted = Vec::new();
        let mut references = Vec::new();
        for (block, content) in message.content.iter().enumerate() {
            let ContentBlock::Image { source, detail } = content else { continue };
            image += 1;
            if !source.uri.starts_with("data:image/") { continue; }
            let key = (&source.uri, &source.media_type, detail);
            let location = (batch, position + 1, image);
            let first = *previews.entry(key).or_insert(location);
            if first != location && can_reference {
                omitted.push(block);
                references.push(json!({"image":image,
                    "same_as":{"tool_batch":first.0,"call":first.1,"image":first.2}}));
            }
        }
        if omitted.is_empty() { continue; }
        let Some(rendered) = reference_previews(message, &omitted, references) else { continue };
        result.extend_from_slice(&messages[result.len()..index]);
        result.push(rendered);
    }
    if result.is_empty() {
        projected
    } else {
        result.extend_from_slice(&messages[result.len()..]);
        Cow::Owned(result)
    }
}

fn reference_previews(message: &Message, omitted: &[usize], references: Vec<Value>) -> Option<Message> {
    // Legacy file previews carried plain text. Keep extra blocks and their
    // recorded positions unchanged when replaying those messages.
    if message.provider_extensions["aros"]["file_preview"] == true {
        let mut content = Vec::with_capacity(message.content.len());
        for (&block, reference) in omitted.iter().zip(&references) {
            content.extend_from_slice(&message.content[content.len()..block]);
            let target = &reference["same_as"];
            content.push(ContentBlock::Text {
                text: format!("[Same preview as tool batch {}, call {}, image {}.]",
                    target["tool_batch"], target["call"], target["image"]),
            });
        }
        content.extend_from_slice(&message.content[content.len()..]);
        return Some(Message {
            message_id: message.message_id.clone(),
            role: message.role,
            content,
            tool_call_id: message.tool_call_id.clone(),
            tool_calls: message.tool_calls.clone(),
            provider_extensions: message.provider_extensions.clone(),
        });
    }
    let ContentBlock::Text { text } = message.content.first()? else { return None };
    let mut metadata = serde_json::from_str::<serde_json::Map<String, Value>>(text).ok()?;
    if metadata.contains_key("preview_references") { return None; }
    metadata.insert("preview_references".into(), Value::Array(references));
    let mut rendered = Message::text(&message.message_id, MessageRole::Tool, Value::Object(metadata).to_string());
    rendered.tool_call_id.clone_from(&message.tool_call_id);
    rendered.tool_calls.clone_from(&message.tool_calls);
    rendered.provider_extensions.clone_from(&message.provider_extensions);
    let mut from = 1;
    for &block in omitted {
        rendered.content.extend_from_slice(&message.content[from..block]);
        from = block + 1;
    }
    rendered.content.extend_from_slice(&message.content[from..]);
    if let Some(usage) = rendered.provider_extensions.get_mut(crate::runtime_observation::USAGE_EXTENSION) {
        if let Some(position) = usage["content_index"].as_u64() {
            let removed = omitted.partition_point(|&block| block < position as usize);
            usage["content_index"] = json!(position - removed as u64);
        }
    }
    Some(rendered)
}

fn unavailable_recording(model: &ModelConfig, block: &ContentBlock) -> Option<&'static str> {
    let (source, modality) = match block {
        ContentBlock::Audio { source, .. } => (source, "audio"),
        ContentBlock::File { source } if source.media_type.starts_with("video/") => (source, "video"),
        ContentBlock::File { source } if source.media_type.starts_with("audio/") => (source, "audio"),
        _ => return None,
    };
    if !source.uri.starts_with("data:") {
        return None;
    }
    (excludes(model, modality) || !matches!(super::Provider::resolve(&model.provider), Ok(super::Provider::Gemini)))
        .then_some(modality)
}

pub(crate) fn project<'a>(model: &ModelConfig, messages: &'a [Message]) -> Cow<'a, [Message]> {
    let mut result = Vec::new();
    for (i, message) in messages.iter().enumerate().filter(|(_, m)| m.role == MessageRole::Tool) {
        let mut content = Vec::new();
        for (j, block) in message.content.iter().enumerate() {
            let Some(kind) = unavailable_recording(model, block) else { continue };
            content.extend_from_slice(&message.content[content.len()..j]);
            content.push(ContentBlock::Text {
                text: format!("[Tool {kind} not sent to this model. Original retained at message {}, content block {}.]", i + 1, j + 1),
            });
        }
        if content.is_empty() { continue; }
        content.extend_from_slice(&message.content[content.len()..]);
        result.extend_from_slice(&messages[result.len()..i]);
        result.push(Message {
            message_id: message.message_id.clone(),
            role: MessageRole::Tool,
            content,
            tool_calls: message.tool_calls.clone(),
            tool_call_id: message.tool_call_id.clone(),
            provider_extensions: message.provider_extensions.clone(),
        });
    }
    if !result.is_empty() {
        result.extend_from_slice(&messages[result.len()..]);
    }
    if !excludes_images(model) || !contains_images(messages) {
        return if result.is_empty() { Cow::Borrowed(messages) } else { Cow::Owned(result) };
    }
    if result.is_empty() { result = messages.to_vec(); }
    for (message_index, (message, original)) in result.iter_mut().zip(messages).enumerate() {
        for (index, block) in message.content.iter_mut().enumerate() {
            let position = format!("message {}, content block {}", message_index + 1, index + 1);
            match block {
                ContentBlock::Image { source, .. } => {
                    *block = ContentBlock::Text { text: reference(&position, Some(&source.uri)) };
                }
                ContentBlock::File { source } if source.media_type.starts_with("image/") => {
                    *block = ContentBlock::Text { text: reference(&position, Some(&source.uri)) };
                }
                ContentBlock::Native { provider, data } if contains_native_image(data) => {
                    let text = reference(&position, native_uri(data));
                    if native_image(data) {
                        *block = ContentBlock::Text { text };
                    } else {
                        project_native(data, provider, &original.role, &text);
                    }
                }
                _ => {}
            }
        }
        if message.provider_extensions.get("images").and_then(Value::as_array)
            .is_some_and(|images| !images.is_empty()) {
            message.provider_extensions.remove("images");
            message.content.push(ContentBlock::Text {
                text: reference(&format!("message {}, native images", message_index + 1), None),
            });
        }
        if let Some(value) = message.provider_extensions.get_mut("response_output") {
            project_native(value, &model.provider, &original.role,
                &reference(&format!("message {}, native response output", message_index + 1), None));
        }
    }
    Cow::Owned(result)
}
