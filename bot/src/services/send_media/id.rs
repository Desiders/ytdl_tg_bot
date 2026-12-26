use super::upload::{SendPhotoUrl, SendPhotoUrlInput};
use crate::{
    entities::{MediaDescription, MediaInPlaylist, MediaOptions},
    interactors::Interactor,
    services::messenger::{
        DeleteMessageRequest, EditMediaByIdRequest, EditTarget, MessengerError, MessengerPort, SendMediaByIdRequest, SendMediaGroupRequest,
        SentMessage, UploadTarget,
    },
    value_objects::MediaType,
};
use downloader_client::outcome::ExecutionOutcome;
use futures_util::FutureExt as _;

use std::sync::Arc;
use url::Url;

pub struct SendMediaInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub edit_message_id: Option<i64>,
    pub id: &'a str,
    pub webpage_url: Option<&'a Url>,
    pub link_label: Option<&'a str>,
    pub media_title: Option<&'a str>,
    pub description: Option<&'a MediaDescription>,
    pub caption: Option<&'a str>,
}

pub struct SendPlaylistInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub shared_caption: bool,
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub edit_message_id: Option<i64>,
    pub playlist: &'a [MediaInPlaylist],
    pub link_label: Option<&'a str>,
    pub caption: Option<&'a str>,
}

pub struct EditMediaInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub inline_message_id: &'a str,
    pub id: &'a str,
    pub webpage_url: Option<&'a Url>,
    pub link_label: Option<&'a str>,
    pub media_title: Option<&'a str>,
    pub description: Option<&'a MediaDescription>,
}

pub struct SendVideo<Messenger> {
    messenger: Arc<Messenger>,
}

impl<Messenger> SendVideo<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>) -> Self {
        Self { messenger }
    }
}

impl<Messenger> Interactor<SendMediaInput<'_>> for &SendVideo<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = SentMessage;
    type Err = MessengerError;

    async fn execute(self, input: SendMediaInput<'_>) -> Result<Self::Output, Self::Err> {
        if let Some(message_id) = input.edit_message_id {
            match self
                .messenger
                .edit_video_by_id(EditMediaByIdRequest {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    target: EditTarget::ChatMessage {
                        chat_id: input.chat_id,
                        message_id,
                    },
                    remote_id: input.id,
                    webpage_url: input.webpage_url,
                    link_label: input.link_label,
                    media_title: input.media_title,
                    description: input.description,
                    caption: input.caption,
                })
                .await
            {
                Ok(()) => return Ok(SentMessage { message_id }),
                Err(MessengerError::EditTargetUnavailable(_)) => {}
                Err(err) => return Err(err),
            }
        }
        let sent = self
            .messenger
            .send_video_by_id(SendMediaByIdRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                chat_id: input.chat_id,
                reply_to_message_id: input.reply_to_message_id,
                remote_id: input.id,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
                media_title: input.media_title,
                description: input.description,
                caption: input.caption,
            })
            .await?;
        if let Some(message_id) = input.edit_message_id {
            let _ = self
                .messenger
                .delete_message(DeleteMessageRequest {
                    outcome: Some(input.outcome),
                    chat_id: input.chat_id,
                    message_id,
                })
                .await;
        }
        Ok(sent)
    }
}

pub struct SendAudio<Messenger> {
    messenger: Arc<Messenger>,
}

impl<Messenger> SendAudio<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>) -> Self {
        Self { messenger }
    }
}

pub struct SendPhoto<Messenger> {
    messenger: Arc<Messenger>,
}

impl<Messenger> SendPhoto<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>) -> Self {
        Self { messenger }
    }
}

impl<Messenger> Interactor<SendMediaInput<'_>> for &SendAudio<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = SentMessage;
    type Err = MessengerError;

    async fn execute(self, input: SendMediaInput<'_>) -> Result<Self::Output, Self::Err> {
        if let Some(message_id) = input.edit_message_id {
            match self
                .messenger
                .edit_audio_by_id(EditMediaByIdRequest {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    target: EditTarget::ChatMessage {
                        chat_id: input.chat_id,
                        message_id,
                    },
                    remote_id: input.id,
                    webpage_url: input.webpage_url,
                    link_label: input.link_label,
                    media_title: input.media_title,
                    description: input.description,
                    caption: input.caption,
                })
                .await
            {
                Ok(()) => return Ok(SentMessage { message_id }),
                Err(MessengerError::EditTargetUnavailable(_)) => {}
                Err(err) => return Err(err),
            }
        }
        let sent = self
            .messenger
            .send_audio_by_id(SendMediaByIdRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                chat_id: input.chat_id,
                reply_to_message_id: input.reply_to_message_id,
                remote_id: input.id,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
                media_title: input.media_title,
                description: input.description,
                caption: input.caption,
            })
            .await?;
        if let Some(message_id) = input.edit_message_id {
            let _ = self
                .messenger
                .delete_message(DeleteMessageRequest {
                    outcome: Some(input.outcome),
                    chat_id: input.chat_id,
                    message_id,
                })
                .await;
        }
        Ok(sent)
    }
}

impl<Messenger> Interactor<SendMediaInput<'_>> for &SendPhoto<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = SentMessage;
    type Err = MessengerError;

    async fn execute(self, input: SendMediaInput<'_>) -> Result<Self::Output, Self::Err> {
        if let Some(message_id) = input.edit_message_id {
            self.messenger
                .edit_photo_by_id(EditMediaByIdRequest {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    target: EditTarget::ChatMessage {
                        chat_id: input.chat_id,
                        message_id,
                    },
                    remote_id: input.id,
                    webpage_url: input.webpage_url,
                    link_label: input.link_label,
                    media_title: input.media_title,
                    description: input.description,
                    caption: input.caption,
                })
                .await?;
            return Ok(SentMessage { message_id });
        }
        self.messenger
            .send_photo_by_id(SendMediaByIdRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                chat_id: input.chat_id,
                reply_to_message_id: input.reply_to_message_id,
                remote_id: input.id,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
                media_title: input.media_title,
                description: input.description,
                caption: input.caption,
            })
            .await
    }
}

pub struct EditVideo<Messenger> {
    messenger: Arc<Messenger>,
}

impl<Messenger> EditVideo<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>) -> Self {
        Self { messenger }
    }
}

impl<Messenger> Interactor<EditMediaInput<'_>> for &EditVideo<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = MessengerError;

    async fn execute(self, input: EditMediaInput<'_>) -> Result<Self::Output, Self::Err> {
        self.messenger
            .edit_video_by_id(EditMediaByIdRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                target: EditTarget::InlineMessage {
                    inline_message_id: input.inline_message_id,
                },
                remote_id: input.id,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
                media_title: input.media_title,
                description: input.description,
                caption: None,
            })
            .await
    }
}

pub struct EditAudio<Messenger> {
    messenger: Arc<Messenger>,
}

impl<Messenger> EditAudio<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>) -> Self {
        Self { messenger }
    }
}

pub struct EditPhoto<Messenger> {
    messenger: Arc<Messenger>,
}

impl<Messenger> EditPhoto<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>) -> Self {
        Self { messenger }
    }
}

impl<Messenger> Interactor<EditMediaInput<'_>> for &EditAudio<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = MessengerError;

    async fn execute(self, input: EditMediaInput<'_>) -> Result<Self::Output, Self::Err> {
        self.messenger
            .edit_audio_by_id(EditMediaByIdRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                target: EditTarget::InlineMessage {
                    inline_message_id: input.inline_message_id,
                },
                remote_id: input.id,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
                media_title: input.media_title,
                description: input.description,
                caption: None,
            })
            .await
    }
}

impl<Messenger> Interactor<EditMediaInput<'_>> for &EditPhoto<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = ();
    type Err = MessengerError;

    async fn execute(self, input: EditMediaInput<'_>) -> Result<Self::Output, Self::Err> {
        self.messenger
            .edit_photo_by_id(EditMediaByIdRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                target: EditTarget::InlineMessage {
                    inline_message_id: input.inline_message_id,
                },
                remote_id: input.id,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
                media_title: input.media_title,
                description: input.description,
                caption: None,
            })
            .await
    }
}

pub struct SendPlaylist<Messenger> {
    messenger: Arc<Messenger>,
    upload_photo: Arc<SendPhotoUrl<Messenger>>,
    receiver_chat_id: i64,
}

impl<Messenger> SendPlaylist<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>, upload_photo: Arc<SendPhotoUrl<Messenger>>, receiver_chat_id: i64) -> Self {
        Self {
            messenger,
            upload_photo,
            receiver_chat_id,
        }
    }

    async fn resend_with_uploaded_photos(&self, request: SendMediaGroupRequest<'_>) -> Result<Option<SentMessage>, MessengerError>
    where
        Messenger: MessengerPort,
    {
        let mut items = request.items.to_vec();
        for item in &mut items {
            let Some(photo_url) = item.photo_url() else { continue };
            let photo_url = Url::parse(photo_url).map_err(|err| MessengerError::new(err.to_string()))?;
            let uploaded = self
                .upload_photo
                .download_and_upload(SendPhotoUrlInput {
                    outcome: request.outcome,
                    media_options: request.media_options,
                    target: UploadTarget::Staging {
                        chat_id: self.receiver_chat_id,
                    },
                    photo_url: &photo_url,
                    media_title: None,
                    description: None,
                    webpage_url: item.webpage_url.as_ref().unwrap_or(&photo_url),
                    link_label: None,
                })
                .await?;
            item.file_id = uploaded.remote_id.into();
        }
        self.messenger
            .send_media_group(SendMediaGroupRequest {
                items: &items,
                retry_server_errors: false,
                ..request
            })
            .await
    }
}

impl<Messenger> Interactor<SendPlaylistInput<'_>> for &SendPlaylist<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = Option<SentMessage>;
    type Err = MessengerError;

    async fn execute(self, input: SendPlaylistInput<'_>) -> Result<Self::Output, Self::Err> {
        if input.playlist.is_empty() {
            return Ok(None);
        }
        if let [item] = input.playlist {
            if input.edit_message_id.is_some() {
                let input = SendMediaInput {
                    outcome: input.outcome,
                    media_options: input.media_options,
                    chat_id: input.chat_id,
                    reply_to_message_id: input.reply_to_message_id,
                    edit_message_id: input.edit_message_id,
                    id: &item.file_id,
                    webpage_url: item.webpage_url.as_ref(),
                    link_label: input.link_label,
                    media_title: item.title.as_deref(),
                    description: item.description.as_ref(),
                    caption: input.caption,
                };
                let messenger = Arc::clone(&self.messenger);
                return match item.media_type {
                    MediaType::Video => SendVideo::new(messenger).execute(input).await,
                    MediaType::Audio => SendAudio::new(messenger).execute(input).await,
                    MediaType::Photo => SendPhoto::new(messenger).execute(input).await,
                }
                .map(Some);
            }
        }
        let request = SendMediaGroupRequest {
            outcome: input.outcome,
            media_options: input.media_options,
            shared_caption: input.shared_caption,
            chat_id: input.chat_id,
            reply_to_message_id: input.reply_to_message_id,
            items: input.playlist,
            link_label: input.link_label,
            caption: input.caption,
            retry_server_errors: true,
        };
        let result = self.messenger.send_media_group(request).await;

        // Post expansion uses at most one Telegram group. Never resend a partial delivery.
        let Err(MessengerError::PartialGroup { sent: 0, failures, .. }) = &result else {
            return result;
        };
        if input.outcome.is_uncertain()
            || !matches!(failures.as_slice(), [(range, MessengerError::MediaUrlFetchFailed(_))] if *range == (0..input.playlist.len()))
            || !input.playlist.iter().any(|item| item.photo_url().is_some())
        {
            return result;
        }

        self.resend_with_uploaded_photos(request).boxed().await
    }
}
