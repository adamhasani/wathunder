//! Meta AI messages.
//!
//! A message that invokes Meta AI arrives wrapped in `bot_invoke_message`, and
//! Meta AI answers with a `rich_response_message`: a list of parts, each text,
//! code, a table, a formula, an image, or a map. The parts that are text at
//! heart become one text message, code in a WhatsApp monospace block; a reply
//! with none of them shows as an unsupported message rather than vanishing.

use super::*;
use whatsapp_rust::waproto::whatsapp::AIRichResponseMessage;
use whatsapp_rust::waproto::whatsapp::AIRichResponseSubMessage;

/// What an unreadable reply is called in its placeholder.
const UNREADABLE: &str = "Meta AI reply";

/// What a direct message to a native `@bot` needs before it goes out, the
/// way WA Web and Baileys prepare it (`prepareMessageForBot` +
/// `buildDirectBotNode`): a 32-byte `messageSecret` the bot encrypts its
/// `msmsg` reply with, the bot's default persona in `botMetadata`, and the
/// `<bot>` stanza child that marks a direct bot chat. Without them the
/// server accepts the stanza (one tick) and the bot never answers: that is
/// what Meta AI did with plain DM sends. Returns the stanza node to attach.
pub(super) fn prepare_direct_bot(
    message: &mut wa::Message,
    bot: &Jid,
    account_persona: Option<&str>,
) -> whatsapp_rust::wacore_binary::Node {
    let context = message.message_context_info.get_or_insert_default();
    if context
        .message_secret
        .as_deref()
        .is_none_or(|secret| secret.len() != 32)
    {
        context.message_secret = Some(rand::random::<[u8; 32]>().to_vec());
    }
    let meta = context.bot_metadata.get_or_insert_default();
    // Baileys/WA Web send no capability_metadata for Meta AI; an empty one
    // is not what the official client sends. Muse's library path adds its
    // own, and setting persona here would suppress it, so keep it for Muse.
    if bot.user_base() == "1807055946647697" && meta.capability_metadata.is_unset() {
        meta.capability_metadata = MessageField::some(wa::BotCapabilityMetadata::default());
    }
    if meta.persona_id.as_deref().is_none_or(str::is_empty) {
        meta.persona_id = Some(
            account_persona
                .map(str::trim)
                .filter(|persona| !persona.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| match bot.user_base() {
                    // Muse (Hatch) and Meta AI default personas, as Baileys ships.
                    "1807055946647697" => "1807055946647697$1".to_owned(),
                    _ => "867051314767696$760019659443059".to_owned(),
                }),
        );
    }
    let mut node =
        whatsapp_rust::NodeBuilder::new("bot").attr("agent_engagement_type", "direct_chat");
    // Baileys getBotPersonaType: Hatch/Muse and sidechat omit persona_type,
    // Meta AI and the business assistant are "default", the AI hub "1p",
    // every other bot "ugc".
    let persona_type = match bot.user_base() {
        "1807055946647697" | "2942131436135992" | "867051314767696555" => None,
        "867051314767696" | "718584497008509" => Some("default"),
        "1807055946647698" => Some("1p"),
        _ => Some("ugc"),
    };
    if let Some(persona_type) = persona_type {
        node = node.attr("persona_type", persona_type);
    }
    node.build()
}

/// The message inside a Meta AI invocation, unwrapped like the library's own
/// wrappers.
pub(super) fn invoked(base: &wa::Message) -> Option<&wa::Message> {
    base.bot_invoke_message
        .as_option()
        .and_then(|wrapper| wrapper.message.as_option())
        .map(|inner| inner.base_message())
}

/// A rich response as the text it reads as.
pub(super) fn content(reply: &AIRichResponseMessage) -> Content {
    let mut parts: Vec<String> = reply.submessages.iter().filter_map(part).collect();
    if parts.is_empty() {
        // Newer replies carry no readable submessages at all: the whole
        // answer rides in `unified_response.data`, a JSON document (often
        // base64-wrapped) of sections whose primitives hold the text.
        parts = reply
            .unified_response
            .as_option()
            .and_then(|unified| unified.data.as_deref())
            .map(unified_parts)
            .unwrap_or_default();
    }
    if parts.is_empty() {
        return Content::Unsupported {
            what: UNREADABLE.to_owned(),
        };
    }
    Content::Text {
        text: parts.join("\n\n"),
        preview: None,
    }
}

/// The readable text inside a unified response payload: the markdown and
/// code primitives of its sections, in order. Anything else (HTML cards,
/// media, actions) contributes nothing rather than leaking markup.
fn unified_parts(data: &[u8]) -> Vec<String> {
    use base64::Engine;
    let json = serde_json::from_slice::<serde_json::Value>(data)
        .ok()
        .and_then(|value| match value {
            // Some replies double-encode: a JSON string holding the document.
            serde_json::Value::String(inner) => serde_json::from_str(&inner)
                .ok()
                .or(Some(serde_json::Value::String(inner))),
            other => Some(other),
        })
        .or_else(|| {
            let text = std::str::from_utf8(data).ok()?.trim();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(text)
                .ok()?;
            serde_json::from_slice(&decoded).ok()
        });
    let Some(json) = json else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    collect_unified(&json, &mut parts);
    parts
}

fn collect_unified(value: &serde_json::Value, parts: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            let kind = map
                .get("__typename")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let text = ["text", "markdown", "content", "body"]
                .iter()
                .find_map(|field| map.get(*field).and_then(serde_json::Value::as_str));
            // Muse replies ride the same unified payload with other
            // primitive names; any text-bearing primitive that is not an
            // HTML card reads as text.
            // Any primitive carrying markdown/text reads as text, whatever
            // its type name (Muse and Meta AI name theirs differently);
            // HTML cards stay out so markup never leaks into the chat.
            if !kind.contains("Html") && !kind.contains("Code") {
                if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                    parts.push(text.trim_end().to_owned());
                    return;
                }
            }
            if kind.contains("Code") {
                let code = map
                    .get("code_content")
                    .or_else(|| map.get("code"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|code| !code.trim().is_empty());
                if let Some(code) = code {
                    parts.push(format!("```\n{}\n```", code.trim_matches('\n')));
                    return;
                }
            }
            for child in map.values() {
                collect_unified(child, parts);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_unified(item, parts);
            }
        }
        _ => {}
    }
}

fn part(part: &AIRichResponseSubMessage) -> Option<String> {
    let mut pieces = Vec::new();
    if let Some(text) = part
        .message_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        pieces.push(text.trim_end().to_owned());
    }
    if let Some(code) = part.code_metadata.as_option() {
        let body: String = code
            .code_blocks
            .iter()
            .filter_map(|block| block.code_content.as_deref())
            .collect();
        let body = body.trim_matches('\n');
        if !body.trim().is_empty() {
            pieces.push(format!("```\n{body}\n```"));
        }
    }
    if let Some(table) = part.table_metadata.as_option() {
        let rows = table
            .title
            .iter()
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .chain(
                table
                    .rows
                    .iter()
                    .filter(|row| !row.items.is_empty())
                    .map(|row| row.items.join(" | ")),
            )
            .collect::<Vec<_>>();
        if !rows.is_empty() {
            pieces.push(rows.join("\n"));
        }
    }
    if let Some(text) = part
        .latex_metadata
        .as_option()
        .and_then(|latex| latex.text.as_deref())
        .filter(|text| !text.trim().is_empty())
    {
        pieces.push(text.trim_end().to_owned());
    }
    if let Some(text) = part
        .image_metadata
        .as_option()
        .and_then(|image| image.image_text.as_deref())
        .filter(|text| !text.trim().is_empty())
    {
        pieces.push(text.trim_end().to_owned());
    }
    (!pieces.is_empty()).then(|| pieces.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::waproto::whatsapp::{
        AIRichResponseCodeMetadata, AIRichResponseMapMetadata, AIRichResponseTableMetadata,
        ai_rich_response_code_metadata::AIRichResponseCodeBlock,
        ai_rich_response_table_metadata::AIRichResponseTableRow,
    };

    fn text(text: &str) -> AIRichResponseSubMessage {
        {
            let mut proto = AIRichResponseSubMessage::default();
            proto.message_text = Some(text.into());
            proto
        }
    }

    fn reply(parts: Vec<AIRichResponseSubMessage>) -> wa::Message {
        {
            let mut proto = wa::Message::default();
            proto.rich_response_message = MessageField::some({
                let mut proto = AIRichResponseMessage::default();
                proto.submessages = parts;
                proto
            });
            // Bot replies carry their bot metadata here.
            proto.message_context_info = MessageField::some(wa::MessageContextInfo::default());
            proto
        }
    }

    #[test]
    fn a_rich_reply_reads_as_one_text_message() {
        let code = {
            let mut proto = AIRichResponseSubMessage::default();
            proto.code_metadata = MessageField::some({
                let mut proto = AIRichResponseCodeMetadata::default();
                proto.code_language = Some("rust".into());
                proto.code_blocks = ["fn main() ", "{}", "\n"]
                    .into_iter()
                    .map(|piece| {
                        let mut proto = AIRichResponseCodeBlock::default();
                        proto.code_content = Some(piece.into());
                        proto
                    })
                    .collect();
                proto
            });
            proto
        };
        let table = {
            let mut proto = AIRichResponseSubMessage::default();
            proto.table_metadata = MessageField::some({
                let mut proto = AIRichResponseTableMetadata::default();
                proto.title = Some("Planets".into());
                proto.rows = vec![
                    {
                        let mut proto = AIRichResponseTableRow::default();
                        proto.items = vec!["Name".into(), "Moons".into()];
                        proto.is_heading = Some(true);
                        proto
                    },
                    {
                        let mut proto = AIRichResponseTableRow::default();
                        proto.items = vec!["Mars".into(), "2".into()];
                        proto.is_heading = None;
                        proto
                    },
                ];
                proto
            });
            proto
        };
        let map = {
            let mut proto = AIRichResponseSubMessage::default();
            proto.map_metadata = MessageField::some(AIRichResponseMapMetadata::default());
            proto
        };
        let message = reply(vec![text("Here you go:\n"), code, table, map]);
        assert_eq!(
            classify(&message),
            Some(Content::text(
                "Here you go:\n\n```\nfn main() {}\n```\n\nPlanets\nName | Moons\nMars | 2"
            ))
        );
    }

    #[test]
    fn a_unified_only_reply_reads_its_markdown_sections() {
        use base64::Engine;
        let json = serde_json::json!({
            "response_id": "fixture",
            "sections": [
                {"view_model": {"__typename": "GenAISingleLayoutViewModel",
                    "primitive": {"__typename": "GenAIMarkdownTextUXPrimitive",
                        "text": "Halo! Ada yang bisa kubantu?", "inline_entities": []}}},
                {"view_model": {"__typename": "GenAISingleLayoutViewModel",
                    "primitive": {"__typename": "GenAIaeacdsnwHtmlPrimitive",
                        "payload": "<html>secret markup</html>", "trusted_sources": []}}},
            ]
        })
        .to_string();
        for data in [
            json.clone().into_bytes(),
            base64::engine::general_purpose::STANDARD
                .encode(&json)
                .into_bytes(),
        ] {
            let mut proto = wa::Message::default();
            proto.rich_response_message = MessageField::some({
                let mut proto = AIRichResponseMessage::default();
                proto.unified_response = MessageField::some({
                    let mut proto =
                        whatsapp_rust::waproto::whatsapp::AIRichResponseUnifiedResponse::default();
                    proto.data = Some(data);
                    proto
                });
                proto
            });
            assert_eq!(
                classify(&proto),
                Some(Content::text("Halo! Ada yang bisa kubantu?"))
            );
        }
    }

    #[test]
    fn a_reply_without_readable_parts_is_a_placeholder() {
        let map = {
            let mut proto = AIRichResponseSubMessage::default();
            proto.map_metadata = MessageField::some(AIRichResponseMapMetadata::default());
            proto
        };
        for message in [reply(Vec::new()), reply(vec![map, text("  ")])] {
            assert_eq!(
                classify(&message),
                Some(Content::Unsupported {
                    what: UNREADABLE.into()
                })
            );
        }
    }

    #[test]
    fn a_reply_keeps_its_quote() {
        let message = {
            let mut proto = wa::Message::default();
            proto.rich_response_message = MessageField::some({
                let mut proto = AIRichResponseMessage::default();
                proto.submessages = vec![text("Answer")];
                proto.context_info = MessageField::some({
                    let mut proto = wa::ContextInfo::default();
                    proto.stanza_id = Some("question".into());
                    proto
                });
                proto
            });
            proto
        };
        assert_eq!(
            context_of(&message).and_then(|context| context.stanza_id.as_deref()),
            Some("question")
        );
    }

    #[test]
    fn an_invocation_shows_the_message_inside_it() {
        let invocation = {
            let mut proto = wa::Message::default();
            proto.bot_invoke_message = MessageField::some({
                let mut proto = wa::message::FutureProofMessage::default();
                proto.message = MessageField::some({
                    let mut proto = wa::Message::default();
                    proto.extended_text_message = MessageField::some({
                        let mut proto = wa::message::ExtendedTextMessage::default();
                        proto.text = Some("@Meta AI what is a moth?".into());
                        proto.context_info = MessageField::some({
                            let mut proto = wa::ContextInfo::default();
                            proto.mentioned_jid = vec!["fixture@bot".into()];
                            proto
                        });
                        proto
                    });
                    proto
                });
                proto
            });
            proto.message_context_info = MessageField::some(wa::MessageContextInfo::default());
            proto
        };
        assert_eq!(
            classify(&invocation),
            Some(Content::text("@Meta AI what is a moth?"))
        );
        assert_eq!(mentioned_of(&invocation), ["fixture@bot"]);
    }

    #[test]
    fn unknown_content_with_context_info_is_a_placeholder_and_metadata_alone_is_not() {
        let unknown = {
            let mut proto = wa::Message::default();
            proto.music_message = MessageField::some({
                let mut proto = wa::message::MusicMessage::default();
                proto.song_uri = Some("https://example.invalid/song".into());
                proto
            });
            proto.message_context_info = MessageField::some(wa::MessageContextInfo::default());
            proto
        };
        assert!(matches!(
            classify(&unknown),
            Some(Content::Unsupported { .. })
        ));
        let metadata = {
            let mut proto = wa::Message::default();
            proto.message_context_info = MessageField::some(wa::MessageContextInfo::default());
            proto
        };
        assert_eq!(classify(&metadata), None);
        let key_share = {
            let mut proto = wa::Message::default();
            proto.sender_key_distribution_message = MessageField::some(Default::default());
            proto.message_context_info = MessageField::some(wa::MessageContextInfo::default());
            proto
        };
        assert_eq!(classify(&key_share), None);
    }
    #[test]
    fn a_direct_bot_send_carries_secret_persona_and_bot_node() {
        for (jid, persona, persona_type) in [
            (
                "867051314767696@bot",
                "867051314767696$760019659443059",
                Some("default"),
            ),
            ("1807055946647697@bot", "1807055946647697$1", None),
        ] {
            let mut message = wa::Message::default();
            message.conversation = Some("hi".into());
            let bot: Jid = jid.parse().unwrap();
            let node = prepare_direct_bot(&mut message, &bot, None);
            let context = message.message_context_info.as_option().unwrap();
            assert_eq!(context.message_secret.as_deref().map(<[u8]>::len), Some(32));
            assert_eq!(
                context
                    .bot_metadata
                    .as_option()
                    .and_then(|meta| meta.persona_id.as_deref()),
                Some(persona)
            );
            assert_eq!(
                context
                    .bot_metadata
                    .as_option()
                    .is_some_and(|meta| meta.capability_metadata.is_set()),
                jid.starts_with("1807055946647697"),
                "capability metadata only for Muse, as Baileys sends none"
            );
            assert_eq!(node.tag, "bot");
            assert_eq!(
                node.attrs
                    .get("agent_engagement_type")
                    .map(|v| v.as_str().into_owned()),
                Some("direct_chat".to_owned())
            );
            assert_eq!(
                node.attrs
                    .get("persona_type")
                    .map(|v| v.as_str().into_owned()),
                persona_type.map(str::to_owned)
            );
        }
    }

    #[test]
    fn a_unified_reply_with_other_primitive_names_reads_as_text() {
        let json = serde_json::json!({
            "sections": [
                {"primitive": {"__typename": "GenAIParagraphPrimitive",
                    "markdown": "Jawaban Muse di sini."}},
                {"primitive": {"__typename": "GenAIaeacdsnwHtmlPrimitive",
                    "text": "<html>markup</html>"}},
            ]
        })
        .to_string();
        let mut proto = wa::Message::default();
        proto.rich_response_message = MessageField::some({
            let mut proto = AIRichResponseMessage::default();
            proto.unified_response = MessageField::some({
                let mut proto =
                    whatsapp_rust::waproto::whatsapp::AIRichResponseUnifiedResponse::default();
                proto.data = Some(json.into_bytes());
                proto
            });
            proto
        });
        assert_eq!(
            classify(&proto),
            Some(Content::text("Jawaban Muse di sini."))
        );
    }
}
