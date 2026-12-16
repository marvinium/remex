use rmcp::model::{CallToolResult, ContentBlock, ResourceContents};

use crate::agent::error::ToolError;
use crate::agent::image::{ImageData, ImageMediaType, ImageRejected};
use crate::agent::tool::ToolOutput;

pub(crate) fn render_result(result: CallToolResult) -> Result<ToolOutput, ToolError> {
    let rendered = render_content(&result, Images::Attach);
    if result.is_error == Some(true) {
        return Err(ToolError::Execution(rendered.text));
    }
    Ok(ToolOutput::with_images(rendered.text, rendered.images))
}

pub(crate) fn render_text(result: CallToolResult) -> Result<String, String> {
    let rendered = render_content(&result, Images::Omit);
    match result.is_error {
        Some(true) => Err(rendered.text),
        _ => Ok(rendered.text),
    }
}

#[derive(Clone, Copy)]
enum Images {
    Attach,
    Omit,
}

struct Rendered {
    text: String,
    images: Vec<ImageData>,
}

impl From<String> for Rendered {
    fn from(text: String) -> Self {
        Self { text, images: Vec::new() }
    }
}

fn render_content(result: &CallToolResult, images_go: Images) -> Rendered {
    if result.content.is_empty() {
        return match &result.structured_content {
            Some(value) => value.to_string(),
            None => "[the tool returned no content]".to_string(),
        }
        .into();
    }

    let mut images = Vec::new();
    let mut parts: Vec<String> = Vec::with_capacity(result.content.len());
    for block in &result.content {
        parts.push(match block {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::Image(image) => match attach(&image.data, images.len()) {
                Ok(attached) => {
                    let line = match images_go {
                        Images::Attach => format!("image: {} (attached below)", attached.label()),
                        Images::Omit => format!("[image omitted: {}]", attached.label()),
                    };
                    images.push(attached);
                    line
                }
                Err(why) => format!("[image not attached: {why}]"),
            },
            ContentBlock::Audio(audio) => format!(
                "[audio omitted: {}, {}]",
                audio.mime_type,
                crate::agent::image::human_bytes(decoded_len(&audio.data))
            ),
            ContentBlock::Resource(embedded) => match &embedded.resource {
                ResourceContents::TextResourceContents { text, .. } => text.clone(),
                ResourceContents::BlobResourceContents { uri, blob, .. } => {
                    format!("[binary resource omitted: {uri}, {} bytes]", decoded_len(blob))
                }
                _ => "[unsupported resource contents]".to_string(),
            },
            ContentBlock::ResourceLink(link) => match link.description.as_deref() {
                Some(description) if !description.is_empty() => {
                    format!("[resource link: {}] {description}", link.uri)
                }
                _ => format!("[resource link: {}]", link.uri),
            },
            _ => "[unsupported content block]".to_string(),
        });
    }
    Rendered { text: parts.join("\n"), images }
}

fn attach(data: &str, index: usize) -> Result<ImageData, ImageRejected> {
    let bytes = crate::agent::image::decode_base64(data)
        .ok_or_else(|| ImageRejected::Unreadable("the server sent invalid base64".to_string()))?;
    let media = ImageMediaType::sniff(&bytes).ok_or(ImageRejected::NotAnImage)?;
    ImageData::from_bytes(format!("mcp-{index}.{}", media.extension()), &bytes)
}

fn decoded_len(base64: &str) -> usize {
    let padding = base64.bytes().rev().take_while(|b| *b == b'=').count();
    (base64.len() / 4 * 3).saturating_sub(padding.min(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::image::png;
    use crate::agent::mcp::server::McpCallError;

    fn result(json: serde_json::Value) -> CallToolResult {
        serde_json::from_value(json).expect("a CallToolResult")
    }

    fn rendered(json: serde_json::Value) -> String {
        match render_result(result(json)) {
            Ok(out) => out.content,
            Err(err) => panic!("expected a successful result, got {err}"),
        }
    }

    #[test]
    fn text_blocks_are_joined_verbatim() {
        let text = rendered(serde_json::json!({
            "content": [{"type": "text", "text": "first"}, {"type": "text", "text": "second"}]
        }));
        assert_eq!(text, "first\nsecond");
    }

    #[test]
    fn a_readable_image_block_becomes_an_attachment_and_never_the_base64() {
        let raw = png(64, 32);
        let payload = crate::agent::image::encode_base64(&raw);
        let out = render_result(result(serde_json::json!({
            "content": [{"type": "image", "data": payload.clone(), "mimeType": "image/png"}]
        })))
        .expect("a successful result");
        assert_eq!(out.content, "image: mcp-0.png 64×32 png 0 KiB (attached below)");
        assert!(
            !out.content.contains(&payload[..16]),
            "the base64 payload must not reach the model"
        );
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].name, "mcp-0.png");
        assert_eq!(crate::agent::image::decode_base64(&out.images[0].data).unwrap(), raw);
    }

    #[test]
    fn an_image_block_that_is_not_a_readable_image_stays_a_placeholder_without_the_base64() {
        let payload = "A".repeat(4096);
        let out = render_result(result(serde_json::json!({
            "content": [{"type": "image", "data": payload, "mimeType": "image/png"}]
        })))
        .expect("a successful result");
        assert_eq!(
            out.content,
            "[image not attached: not a readable png, jpeg, gif or webp image]"
        );
        assert!(!out.content.contains("AAAA"), "the base64 payload must not reach the model");
        assert!(out.images.is_empty());
    }

    #[test]
    fn as_plain_text_every_image_is_named_as_omitted_and_never_carries_the_base64() {
        let payload = crate::agent::image::encode_base64(&png(64, 32));
        let image =
            serde_json::json!({"type": "image", "data": payload.clone(), "mimeType": "image/png"});
        let text = render_text(result(serde_json::json!({
            "content": [{"type": "text", "text": "two shots"}, image.clone(), image]
        })))
        .expect("a successful result");
        assert_eq!(
            text,
            "two shots\n[image omitted: mcp-0.png 64×32 png 0 KiB]\n\
             [image omitted: mcp-1.png 64×32 png 0 KiB]"
        );
        assert!(!text.contains(&payload[..16]));
    }

    #[test]
    fn as_plain_text_is_error_is_an_err_carrying_the_servers_own_words() {
        let failed = render_text(result(serde_json::json!({
            "content": [{"type": "text", "text": "no such page"}], "isError": true
        })));
        assert_eq!(failed, Err("no such page".to_string()));
    }

    #[test]
    fn an_audio_block_becomes_a_placeholder_too() {
        let text = rendered(serde_json::json!({
            "content": [{"type": "audio", "data": "A".repeat(400), "mimeType": "audio/wav"}]
        }));
        assert_eq!(text, "[audio omitted: audio/wav, 0.3 KiB]");
    }

    #[test]
    fn a_text_resource_is_inlined_and_a_blob_resource_is_a_placeholder() {
        let text = rendered(serde_json::json!({
            "content": [
                {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "hello"}},
                {"type": "resource", "resource": {"uri": "file:///b.png", "blob": "A".repeat(400)}},
            ]
        }));
        assert_eq!(text, "hello\n[binary resource omitted: file:///b.png, 300 bytes]");
    }

    #[test]
    fn a_resource_link_becomes_its_uri_and_description() {
        let text = rendered(serde_json::json!({
            "content": [
                {"type": "resource_link", "uri": "https://e.com/1", "name": "one",
                 "description": "the first one"},
                {"type": "resource_link", "uri": "https://e.com/2", "name": "two"},
            ]
        }));
        assert_eq!(
            text,
            "[resource link: https://e.com/1] the first one\n[resource link: https://e.com/2]"
        );
    }

    #[test]
    fn structured_content_is_shown_only_without_content_as_the_spec_mirrors_it_into_text() {
        let ignored = rendered(serde_json::json!({
            "content": [{"type": "text", "text": "the server serialised it here too"}],
            "structuredContent": {"n": 1}
        }));
        assert_eq!(ignored, "the server serialised it here too");

        let used = rendered(serde_json::json!({"content": [], "structuredContent": {"n": 1}}));
        assert_eq!(used, r#"{"n":1}"#);
    }

    #[test]
    fn a_result_with_nothing_in_it_says_so() {
        assert_eq!(rendered(serde_json::json!({"content": []})), "[the tool returned no content]");
    }

    #[test]
    fn an_oversized_result_is_handed_over_whole_so_the_loop_can_cap_it_with_a_handle() {
        let big = "x".repeat(200 * 1024);
        let out = render_result(result(serde_json::json!({
            "content": [{"type": "text", "text": big.clone()}]
        })))
        .expect("a successful result");
        assert_eq!(out.content, big);

        let err = render_result(result(serde_json::json!({
            "content": [{"type": "text", "text": big.clone()}], "isError": true
        })))
        .expect_err("isError is a tool error");
        assert_eq!(err.to_string(), big);
    }

    #[test]
    fn decoded_len_never_underflows_on_a_short_padded_payload() {
        for (input, expected) in
            [("", 0), ("=", 0), ("==", 0), ("A===", 1), ("AA==", 1), ("AAA=", 2), ("AAAA", 3)]
        {
            assert_eq!(decoded_len(input), expected, "{input:?}");
        }
    }

    #[test]
    fn is_error_becomes_a_tool_error_carrying_the_servers_own_words() {
        let err = render_result(result(serde_json::json!({
            "content": [{"type": "text", "text": "issue 7 does not exist"}], "isError": true
        })))
        .expect_err("isError is a tool error");
        assert!(matches!(err, ToolError::Execution(_)), "{err:?}");
        assert_eq!(err.to_string(), "issue 7 does not exist");
    }

    #[test]
    fn an_absent_is_error_field_is_not_an_error() {
        let plain = serde_json::json!({"content": [{"type": "text", "text": "ok"}]});
        assert_eq!(rendered(plain), "ok");
        assert_eq!(
            rendered(serde_json::json!({
                "content": [{"type": "text", "text": "ok"}], "isError": false
            })),
            "ok"
        );
    }

    #[test]
    fn a_refused_flow_reaches_the_model_still_naming_itself() {
        let cases = [
            (
                McpCallError::InputRequired { server: "github".to_string() },
                "multi-round tool requests",
            ),
            (McpCallError::Task { server: "github".to_string() }, "tasks extension"),
            (
                McpCallError::Timeout {
                    server: "github".to_string(),
                    timeout: std::time::Duration::from_secs(60),
                },
                "may still be running",
            ),
        ];
        for (err, must_name) in cases {
            let wire = err.to_string();
            let tool_error = ToolError::Execution(wire.clone());
            assert!(matches!(tool_error, ToolError::Execution(_)));
            assert_eq!(tool_error.to_string(), wire);
            assert!(tool_error.to_string().contains(must_name), "{wire}");
        }
    }
}
