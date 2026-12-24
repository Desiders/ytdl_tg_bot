pub mod format;
pub mod telegram;

use crate::entities::{MediaDescription, MediaForUpload, MediaInPlaylist, MediaOptions};
use downloader_client::outcome::ExecutionOutcome;

use serde::{Deserialize, Serialize};
use std::{future::Future, ops::Range};
use telers::errors::HandlerError;
use url::Url;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextFormat {
    Html,
}

#[derive(Debug, thiserror::Error)]
pub enum MessengerError {
    #[error("Messenger error: {0}")]
    AdministratorRequired(Box<str>),
    #[error("Messenger error: {0}")]
    EditTargetUnavailable(Box<str>),
    #[error("Messenger error: {0}")]
    MediaUrlFetchFailed(Box<str>),
    #[error("Messenger error: {0}")]
    RichMessageRejected(Box<str>),
    #[error("Telegram requested a wait of {0} seconds")]
    RetryAfter(u64),
    #[error("Sent {sent} of {total} media items: {failures:?}")]
    PartialGroup {
        sent: usize,
        total: usize,
        failures: Vec<(Range<usize>, MessengerError)>,
    },
    #[error("Messenger error: {0}")]
    Other(Box<str>),
}

impl MessengerError {
    pub fn new(message: impl Into<Box<str>>) -> Self {
        Self::Other(message.into())
    }
}

impl From<MessengerError> for HandlerError {
    fn from(value: MessengerError) -> Self {
        Self::new(value)
    }
}

#[derive(Debug)]
pub struct SentMessage {
    pub message_id: i64,
}

pub struct SendTextRequest<'a> {
    pub outcome: Option<&'a ExecutionOutcome>,
    pub chat_id: i64,
    pub message_thread_id: Option<i64>,
    pub text: &'a str,
    pub reply_to_message_id: Option<i64>,
    pub ephemeral: Option<EphemeralMessage>,
    pub format: Option<TextFormat>,
    pub disable_link_preview: bool,
}

pub enum EditTarget<'a> {
    ChatMessage { chat_id: i64, message_id: i64 },
    InlineMessage { inline_message_id: &'a str },
}

pub struct EditTextRequest<'a> {
    pub outcome: Option<&'a ExecutionOutcome>,
    /// Transient download progress may be skipped when Telegram is busy.
    pub is_progress: bool,
    pub target: EditTarget<'a>,
    pub text: &'a str,
    pub format: Option<TextFormat>,
    pub disable_link_preview: bool,
    pub clear_inline_keyboard: bool,
}

pub struct EditCaptionRequest<'a> {
    pub outcome: Option<&'a ExecutionOutcome>,
    pub target: EditTarget<'a>,
    pub text: &'a str,
    pub format: Option<TextFormat>,
    pub clear_inline_keyboard: bool,
}

pub enum ButtonAction {
    Callback(String),
    Url(String),
}

pub struct Button {
    pub text: String,
    pub action: ButtonAction,
}

pub struct Keyboard {
    pub rows: Vec<Vec<Button>>,
}

/// Menu text is always HTML without a link preview.
pub struct SendMenuRequest<'a> {
    pub chat_id: i64,
    pub ephemeral: Option<EphemeralMessage>,
    pub text: &'a str,
    pub keyboard: &'a Keyboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EphemeralMessage {
    pub receiver_user_id: i64,
    pub reply_to_ephemeral_message_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MenuMessage {
    ChatMessage {
        chat_id: i64,
        message_id: i64,
    },
    EphemeralMessage {
        chat_id: i64,
        receiver_user_id: i64,
        ephemeral_message_id: i64,
    },
}

impl MenuMessage {
    #[must_use]
    pub const fn chat_id(self) -> i64 {
        match self {
            Self::ChatMessage { chat_id, .. } | Self::EphemeralMessage { chat_id, .. } => chat_id,
        }
    }
}

pub struct EditMenuRequest<'a> {
    pub outcome: Option<&'a ExecutionOutcome>,
    pub target: MenuMessage,
    pub text: &'a str,
    pub keyboard: &'a Keyboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonStyle {
    Default,
    Success,
    Danger,
}

pub enum RichBlock {
    Heading(String),
    Paragraph(String),
    ExpandableBlockquote(String),
    PhotoSlideshow(Vec<bytes::Bytes>),
    Choice { button: Button, selected: bool, is_best: bool },
    Buttons(Vec<Button>),
    StyledButtons(Vec<(Button, ButtonStyle)>),
}

pub struct SendRichMenuRequest<'a> {
    pub outcome: Option<&'a ExecutionOutcome>,
    pub chat_id: i64,
    pub ephemeral: Option<EphemeralMessage>,
    pub reply_to_message_id: Option<i64>,
    pub blocks: &'a [RichBlock],
}

pub struct EditRichMenuRequest<'a> {
    pub outcome: Option<&'a ExecutionOutcome>,
    pub target: MenuMessage,
    pub blocks: &'a [RichBlock],
}

pub struct AnswerCallbackRequest<'a> {
    pub callback_id: &'a str,
    pub text: Option<&'a str>,
}

pub struct DeleteMessageRequest<'a> {
    pub outcome: Option<&'a ExecutionOutcome>,
    pub chat_id: i64,
    pub message_id: i64,
}

pub struct AnswerInlineErrorRequest<'a> {
    pub query_id: &'a str,
    pub text: &'a str,
}

pub struct AnswerGuestRequest<'a> {
    pub query_id: &'a str,
    pub text: &'a str,
}

pub struct InlineQueryArticle {
    pub id: String,
    pub title: String,
    pub content_text: String,
    pub content_format: Option<TextFormat>,
    pub thumbnail_url: Option<String>,
    pub description: Option<String>,
    pub callback_data: Option<String>,
}

pub struct AnswerInlineQueryRequest<'a> {
    pub query_id: &'a str,
    pub results: Vec<InlineQueryArticle>,
    pub cache_time: i64,
    pub is_personal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadTarget {
    Staging { chat_id: i64 },
    Reply { chat_id: i64, message_id: i64 },
    Edit { chat_id: i64, message_id: i64 },
}

impl UploadTarget {
    /// Staging uploads always include the source, even when it is hidden in the destination chat.
    #[must_use]
    pub fn link_label(self, visible: bool, label: &str) -> Option<&str> {
        (visible || matches!(self, Self::Staging { .. })).then_some(label)
    }

    #[must_use]
    pub const fn chat_id(self) -> i64 {
        match self {
            Self::Staging { chat_id } | Self::Reply { chat_id, .. } | Self::Edit { chat_id, .. } => chat_id,
        }
    }
}

#[derive(Debug)]
pub struct UploadedMedia {
    pub remote_id: Box<str>,
    /// Only direct uploads retain a message for subsequent caption edits.
    pub message: Option<SentMessage>,
}

pub struct UploadVideoRequest<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub target: UploadTarget,
    pub media_for_upload: MediaForUpload,
    pub name: &'a str,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration: Option<i64>,
    pub media_title: Option<&'a str>,
    pub description: Option<&'a MediaDescription>,
    pub webpage_url: &'a Url,
    pub link_label: Option<&'a str>,
}

pub struct UploadAudioRequest<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub target: UploadTarget,
    pub media_for_upload: MediaForUpload,
    pub name: &'a str,
    pub title: Option<&'a str>,
    pub performer: Option<&'a str>,
    pub caption: Option<&'a str>,
    pub duration: Option<i64>,
    pub media_title: Option<&'a str>,
    pub description: Option<&'a MediaDescription>,
    pub webpage_url: &'a Url,
    pub link_label: Option<&'a str>,
}

pub struct UploadPhotoRequest<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub target: UploadTarget,
    pub media_for_upload: MediaForUpload,
    pub name: &'a str,
    pub media_title: Option<&'a str>,
    pub description: Option<&'a MediaDescription>,
    pub webpage_url: &'a Url,
    pub link_label: Option<&'a str>,
}

pub struct UploadPhotoUrlRequest<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub target: UploadTarget,
    pub photo_url: &'a Url,
    pub media_title: Option<&'a str>,
    pub description: Option<&'a MediaDescription>,
    pub webpage_url: &'a Url,
    pub link_label: Option<&'a str>,
}

pub struct SendMediaByIdRequest<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub remote_id: &'a str,
    pub webpage_url: Option<&'a Url>,
    pub link_label: Option<&'a str>,
    pub caption: Option<&'a str>,
    pub media_title: Option<&'a str>,
    pub description: Option<&'a MediaDescription>,
}

pub struct EditMediaByIdRequest<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub target: EditTarget<'a>,
    pub remote_id: &'a str,
    pub webpage_url: Option<&'a Url>,
    pub link_label: Option<&'a str>,
    pub caption: Option<&'a str>,
    pub media_title: Option<&'a str>,
    pub description: Option<&'a MediaDescription>,
}

#[derive(Clone, Copy)]
pub struct SendMediaGroupRequest<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub media_options: MediaOptions,
    pub shared_caption: bool,
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub items: &'a [MediaInPlaylist],
    pub link_label: Option<&'a str>,
    pub caption: Option<&'a str>,
    pub retry_server_errors: bool,
}

pub trait MessengerPort: Send + Sync {
    fn username(&self) -> impl Future<Output = Result<String, MessengerError>> + Send;

    fn is_chat_administrator(&self, chat_id: i64, user_id: i64) -> impl Future<Output = Result<bool, MessengerError>> + Send;

    fn send_text(&self, request: SendTextRequest<'_>) -> impl Future<Output = Result<SentMessage, MessengerError>> + Send;

    fn edit_text(&self, request: EditTextRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn edit_caption(&self, request: EditCaptionRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn delete_message(&self, request: DeleteMessageRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn delete_ephemeral_message(
        &self,
        chat_id: i64,
        receiver_user_id: i64,
        ephemeral_message_id: i64,
    ) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn send_menu(&self, request: SendMenuRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    /// An edit to identical content succeeds without a change.
    fn edit_menu(&self, request: EditMenuRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn send_rich_menu(&self, request: SendRichMenuRequest<'_>) -> impl Future<Output = Result<MenuMessage, MessengerError>> + Send;

    /// An edit to identical content succeeds without a change.
    fn edit_rich_menu(&self, request: EditRichMenuRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn answer_callback(&self, request: AnswerCallbackRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn answer_inline_error(&self, request: AnswerInlineErrorRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn answer_inline_query(&self, request: AnswerInlineQueryRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn answer_guest(&self, request: AnswerGuestRequest<'_>) -> impl Future<Output = Result<String, MessengerError>> + Send;

    fn upload_video(&self, request: UploadVideoRequest<'_>) -> impl Future<Output = Result<UploadedMedia, MessengerError>> + Send;

    fn upload_audio(&self, request: UploadAudioRequest<'_>) -> impl Future<Output = Result<UploadedMedia, MessengerError>> + Send;

    fn upload_photo(&self, request: UploadPhotoRequest<'_>) -> impl Future<Output = Result<UploadedMedia, MessengerError>> + Send;

    fn upload_photo_url(&self, request: UploadPhotoUrlRequest<'_>) -> impl Future<Output = Result<UploadedMedia, MessengerError>> + Send;

    fn send_video_by_id(&self, request: SendMediaByIdRequest<'_>) -> impl Future<Output = Result<SentMessage, MessengerError>> + Send;

    fn send_audio_by_id(&self, request: SendMediaByIdRequest<'_>) -> impl Future<Output = Result<SentMessage, MessengerError>> + Send;

    fn send_photo_by_id(&self, request: SendMediaByIdRequest<'_>) -> impl Future<Output = Result<SentMessage, MessengerError>> + Send;

    fn edit_video_by_id(&self, request: EditMediaByIdRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn edit_audio_by_id(&self, request: EditMediaByIdRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn edit_photo_by_id(&self, request: EditMediaByIdRequest<'_>) -> impl Future<Output = Result<(), MessengerError>> + Send;

    fn send_media_group(
        &self,
        request: SendMediaGroupRequest<'_>,
    ) -> impl Future<Output = Result<Option<SentMessage>, MessengerError>> + Send;
}
