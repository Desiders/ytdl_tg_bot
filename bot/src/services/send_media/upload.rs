use crate::{
    entities::{AudioForUpload, MediaForUpload, MediaOptions},
    interactors::Interactor,
    services::messenger::{
        MessengerError, MessengerPort, UploadAudioRequest, UploadPhotoRequest, UploadPhotoUrlRequest, UploadTarget, UploadVideoRequest,
        UploadedMedia,
    },
};
use downloader_client::outcome::ExecutionOutcome;

use std::sync::Arc;
use url::Url;

#[must_use]
pub const fn target(single: UploadTarget, item_count: usize, receiver_chat_id: i64) -> UploadTarget {
    if item_count == 1 {
        single
    } else {
        UploadTarget::Staging { chat_id: receiver_chat_id }
    }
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

pub struct SendVideoInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub target: UploadTarget,
    pub media_for_upload: MediaForUpload,
    pub name: &'a str,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration: Option<i64>,
    pub description: Option<&'a str>,
    pub webpage_url: &'a Url,
    pub link_label: Option<&'a str>,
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

pub struct SendPhotoUrl<Messenger> {
    messenger: Arc<Messenger>,
}

impl<Messenger> SendPhotoUrl<Messenger> {
    #[must_use]
    pub const fn new(messenger: Arc<Messenger>) -> Self {
        Self { messenger }
    }
}

pub struct SendAudioInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub target: UploadTarget,
    pub audio: AudioForUpload,
    pub media_id: &'a str,
    pub caption: Option<&'a str>,
    pub description: Option<&'a str>,
    pub webpage_url: &'a Url,
    pub link_label: Option<&'a str>,
}

pub struct SendPhotoInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub target: UploadTarget,
    pub media_for_upload: MediaForUpload,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub webpage_url: &'a Url,
    pub link_label: Option<&'a str>,
}

pub struct SendPhotoUrlInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub target: UploadTarget,
    pub photo_url: &'a Url,
    pub description: Option<&'a str>,
    pub webpage_url: &'a Url,
    pub link_label: Option<&'a str>,
}

impl<Messenger> Interactor<SendVideoInput<'_>> for &SendVideo<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = UploadedMedia;
    type Err = MessengerError;

    async fn execute(self, input: SendVideoInput<'_>) -> Result<Self::Output, Self::Err> {
        self.messenger
            .upload_video(UploadVideoRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                target: input.target,
                media_for_upload: input.media_for_upload,
                name: input.name,
                width: input.width,
                height: input.height,
                duration: input.duration,
                description: input.description,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
            })
            .await
    }
}

impl<Messenger> Interactor<SendAudioInput<'_>> for &SendAudio<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = UploadedMedia;
    type Err = MessengerError;

    async fn execute(self, input: SendAudioInput<'_>) -> Result<Self::Output, Self::Err> {
        self.messenger
            .upload_audio(UploadAudioRequest {
                outcome: input.outcome,
                target: input.target,
                media_for_upload: input.audio.file,
                name: input.audio.title.as_deref().unwrap_or(input.media_id),
                title: input.audio.title.as_deref(),
                performer: input.audio.performer.as_deref(),
                caption: input.caption,
                duration: input.audio.duration,
                description: input.description,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
            })
            .await
    }
}

impl<Messenger> Interactor<SendPhotoInput<'_>> for &SendPhoto<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = UploadedMedia;
    type Err = MessengerError;

    async fn execute(self, input: SendPhotoInput<'_>) -> Result<Self::Output, Self::Err> {
        self.messenger
            .upload_photo(UploadPhotoRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                target: input.target,
                media_for_upload: input.media_for_upload,
                name: input.name,
                description: input.description,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
            })
            .await
    }
}

impl<Messenger> Interactor<SendPhotoUrlInput<'_>> for &SendPhotoUrl<Messenger>
where
    Messenger: MessengerPort,
{
    type Output = UploadedMedia;
    type Err = MessengerError;

    async fn execute(self, input: SendPhotoUrlInput<'_>) -> Result<Self::Output, Self::Err> {
        self.messenger
            .upload_photo_url(UploadPhotoUrlRequest {
                outcome: input.outcome,
                media_options: input.media_options,
                target: input.target,
                photo_url: input.photo_url,
                description: input.description,
                webpage_url: input.webpage_url,
                link_label: input.link_label,
            })
            .await
    }
}
