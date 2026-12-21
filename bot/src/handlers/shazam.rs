use crate::{
    entities::{ChatConfig, OwnChatConfig},
    interactors::{shazam, Interactor as _},
    services::messenger::MessengerPort,
};

use froodi::Inject;
use telers::{
    event::{telegram::HandlerResult, EventReturn},
    types::Message,
    Extension,
};
use tracing::instrument;

#[instrument(skip_all)]
pub async fn shazam<Messenger>(
    message: Message,
    Extension(chat_cfg): Extension<ChatConfig>,
    Extension(OwnChatConfig(own_chat_cfg)): Extension<OwnChatConfig>,
    Inject(interactor): Inject<shazam::Shazam<Messenger>>,
) -> HandlerResult
where
    Messenger: MessengerPort,
{
    // The media is either attached to this message (voice/audio/video with the command as a caption)
    // or in the message it replies to (the usual "reply /shazam to a voice" flow). For video the node
    // extracts the audio track, so any of these work.
    let media = |source: &Message| {
        source
            .voice()
            .map(|voice| (voice.file_id.to_string(), voice.file_size))
            .or_else(|| source.audio().map(|audio| (audio.file_id.to_string(), audio.file_size)))
            .or_else(|| source.video().map(|video| (video.file_id.to_string(), video.file_size)))
            .or_else(|| {
                source
                    .video_note()
                    .map(|video_note| (video_note.file_id.to_string(), video_note.file_size))
            })
    };
    // A reply without media falls back to this message.
    let (file_id, file_size) = message
        .reply_to_message()
        .and_then(media)
        .or_else(|| media(&message))
        .map_or((None, None), |(file_id, file_size)| (Some(file_id), file_size));

    interactor
        .execute(shazam::ShazamInput {
            chat_id: message.chat().id(),
            reply_to_message_id: message.message_id(),
            file_id,
            file_size,
            chat_cfg: Some(&chat_cfg),
            own_chat_cfg: own_chat_cfg.as_ref(),
        })
        .await?;
    Ok(EventReturn::Finish)
}
