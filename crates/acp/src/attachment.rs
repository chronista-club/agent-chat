//! prompt の添付: MIME から ACP の content block を選び、agent が名乗る能力と突き合わせる（calculations）。
//!
//! block の形は agy 1.6.4 で確かめた（設計書 01「添付」）。大きさの上限は ACP に宣言の口が無く、
//! engine ごとに違うので、ここでは見ない（呼び手が送る前に見る）。

use agent_client_protocol::v1::schema::{
    AudioContent, BlobResourceContents, ContentBlock, EmbeddedResource, EmbeddedResourceResource,
    ImageContent,
};

/// agent が `initialize` で名乗った、prompt に載せられる content block の種類。
///
/// 名乗りは host と agent の間の約束で、選んだ model が読めることは保証しない（agy の Claude 系の
/// model は音声を読めず、エラーにもならない）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PromptCapabilities {
    pub image: bool,
    pub audio: bool,
    /// `resource` block（PDF・動画など）。
    pub embedded_context: bool,
}

impl From<&agent_client_protocol::v1::schema::PromptCapabilities> for PromptCapabilities {
    fn from(value: &agent_client_protocol::v1::schema::PromptCapabilities) -> Self {
        Self {
            image: value.image,
            audio: value.audio,
            embedded_context: value.embedded_context,
        }
    }
}

/// prompt に並べる添付（base64）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAttachment {
    /// 添付の名前になる URI。`resource` block にだけ載る。agy は model に見せず、エラーの文に使う。
    pub uri: String,
    pub media_type: String,
    pub data: String,
}

impl PromptAttachment {
    /// 送る content block にする。agent が名乗っていない種類なら Err。
    pub(crate) fn into_block(
        self,
        capabilities: PromptCapabilities,
    ) -> Result<ContentBlock, String> {
        let Self {
            uri,
            media_type,
            data,
        } = self;
        let (supported, block) = if media_type.starts_with("image/") {
            (
                capabilities.image,
                ContentBlock::Image(ImageContent::new(data, media_type.clone())),
            )
        } else if media_type.starts_with("audio/") {
            (
                capabilities.audio,
                ContentBlock::Audio(AudioContent::new(data, media_type.clone())),
            )
        } else {
            let blob = BlobResourceContents::new(data, uri).mime_type(media_type.clone());
            (
                capabilities.embedded_context,
                ContentBlock::Resource(EmbeddedResource::new(
                    EmbeddedResourceResource::BlobResourceContents(blob),
                )),
            )
        };
        if supported {
            Ok(block)
        } else {
            Err(format!(
                "この engine は {media_type} の添付に対応していません"
            ))
        }
    }
}
