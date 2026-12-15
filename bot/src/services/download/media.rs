use bytes::Bytes;
use downloader_client::outcome::ExecutionOutcome;
use futures_util::Stream;
use proto::{
    downloader::{DownloadMeta, DownloadRequest, ExactFormat, Section},
    FORMAT_UNAVAILABLE, PHOTO_FORMAT_ID,
};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{sync::mpsc, time::Instant};
use tonic::Code;
use tracing::instrument;
use url::Url;

use crate::{
    entities::{AudioForUpload, Media, MediaByteStream, MediaForUpload, MediaFormat, RawMediaWithFormat, Sections},
    interactors::Interactor,
    services::node_router::{download_media, DownloadErrorKind, DownloadEvent, DownloadSession, NodeRouter},
};

const MEDIA_STREAM_CHANNEL_CAPACITY: usize = 4;
pub const AUDIO_EXT: &str = "m4a";

#[derive(thiserror::Error, Debug)]
pub enum DownloadMediaErrorKind {
    #[error("Selected format is unavailable")]
    FormatUnavailable,
    #[error("Temp dir error: {0}")]
    TempDir(io::Error),
    #[error("Channel error: {0}")]
    Channel(#[from] mpsc::error::SendError<DownloadErrorKind>),
    #[error(transparent)]
    Download(DownloadErrorKind),
}

impl From<DownloadErrorKind> for DownloadMediaErrorKind {
    fn from(error: DownloadErrorKind) -> Self {
        match error {
            DownloadErrorKind::Rpc(status) if status.code() == Code::NotFound && status.message() == FORMAT_UNAVAILABLE => {
                Self::FormatUnavailable
            }
            error => Self::Download(error),
        }
    }
}

pub struct DownloadMediaInput<'a> {
    outcome: &'a ExecutionOutcome,
    url: &'a Url,
    media: &'a Media,
    sections: Option<&'a Sections>,
    formats: Vec<(MediaFormat, Option<RawMediaWithFormat>)>,
    err_sender: mpsc::UnboundedSender<DownloadErrorKind>,
    progress_sender: Option<mpsc::UnboundedSender<String>>,
}

impl<'a> DownloadMediaInput<'a> {
    pub fn new_with_progress(
        outcome: &'a ExecutionOutcome,
        url: &'a Url,
        media: &'a Media,
        sections: Option<&'a Sections>,
        formats: Vec<(MediaFormat, Option<RawMediaWithFormat>)>,
    ) -> (Self, mpsc::UnboundedReceiver<DownloadErrorKind>, mpsc::UnboundedReceiver<String>) {
        let (err_sender, err_receiver) = mpsc::unbounded_channel();
        let (progress_sender, progress_receiver) = mpsc::unbounded_channel();
        (
            Self {
                outcome,
                url,
                media,
                sections,
                formats,
                err_sender,
                progress_sender: Some(progress_sender),
            },
            err_receiver,
            progress_receiver,
        )
    }
}

pub struct DownloadVideo {
    node_router: Arc<NodeRouter>,
}

impl DownloadVideo {
    #[must_use]
    pub const fn new(node_router: Arc<NodeRouter>) -> Self {
        Self { node_router }
    }
}

impl Interactor<DownloadMediaInput<'_>> for &DownloadVideo {
    type Output = Option<(MediaForUpload, MediaFormat, Option<i64>)>;
    type Err = DownloadMediaErrorKind;

    #[instrument(skip_all)]
    async fn execute(
        self,
        DownloadMediaInput {
            outcome,
            url,
            media,
            sections,
            formats,
            err_sender,
            progress_sender,
        }: DownloadMediaInput<'_>,
    ) -> Result<Self::Output, Self::Err> {
        let temp_dir = TempDir::with_prefix("ytdl-tg-bot-").map_err(Self::Err::TempDir)?;

        let mut deadline = Instant::now() + Duration::from_secs(proto::MEDIA_EXECUTION_LIMIT_SECS);
        for (format, raw) in formats {
            let request = DownloadRequest {
                media_type: "video".to_owned(),
                ..download_request(url, &media.id, sections, &format, raw, self.node_router.max_file_size())
            };

            match start_download(
                outcome,
                self.node_router.as_ref(),
                url.domain(),
                request,
                progress_sender.as_ref(),
                &mut deadline,
            )
            .await
            {
                Ok(session) => {
                    let (file, meta) = build_downloaded_media(session, temp_dir, deadline);
                    return Ok(Some((file, downloaded_format(format, &meta), meta.duration)));
                }
                Err(DownloadMediaErrorKind::Download(err)) if !err.is_execution_uncertain() => err_sender.send(err)?,
                Err(err) => return Err(err),
            }
        }

        Ok(None)
    }
}

pub struct DownloadAudio {
    node_router: Arc<NodeRouter>,
}

impl DownloadAudio {
    #[must_use]
    pub const fn new(node_router: Arc<NodeRouter>) -> Self {
        Self { node_router }
    }
}

impl Interactor<DownloadMediaInput<'_>> for &DownloadAudio {
    type Output = Option<(AudioForUpload, MediaFormat)>;
    type Err = DownloadMediaErrorKind;

    #[instrument(skip_all)]
    async fn execute(
        self,
        DownloadMediaInput {
            outcome,
            url,
            media,
            sections,
            formats,
            err_sender,
            progress_sender,
        }: DownloadMediaInput<'_>,
    ) -> Result<Self::Output, Self::Err> {
        let temp_dir = TempDir::with_prefix("ytdl-tg-bot-").map_err(Self::Err::TempDir)?;

        let mut deadline = Instant::now() + Duration::from_secs(proto::MEDIA_EXECUTION_LIMIT_SECS);
        for (format, raw) in formats {
            let request = DownloadRequest {
                media_type: "audio".to_owned(),
                audio_ext: AUDIO_EXT.to_owned(),
                ..download_request(url, &media.id, sections, &format, raw, self.node_router.max_file_size())
            };

            match start_download(
                outcome,
                self.node_router.as_ref(),
                url.domain(),
                request,
                progress_sender.as_ref(),
                &mut deadline,
            )
            .await
            {
                Ok(session) => {
                    let (file, meta) = build_downloaded_media(session, temp_dir, deadline);
                    let format = downloaded_format(format, &meta);
                    let audio = AudioForUpload {
                        file,
                        title: meta.audio_title.or_else(|| media.title.clone()),
                        performer: meta.audio_artist.or_else(|| media.uploader.clone()),
                        duration: meta.duration,
                    };
                    return Ok(Some((audio, format)));
                }
                Err(DownloadMediaErrorKind::Download(err)) if !err.is_execution_uncertain() => err_sender.send(err)?,
                Err(err) => return Err(err),
            }
        }

        Ok(None)
    }
}

pub struct DownloadPhoto {
    node_router: Arc<NodeRouter>,
}

impl DownloadPhoto {
    #[must_use]
    pub const fn new(node_router: Arc<NodeRouter>) -> Self {
        Self { node_router }
    }
}

pub struct DownloadPhotoInput<'a> {
    pub outcome: &'a ExecutionOutcome,
    pub webpage_url: &'a Url,
    pub photo_url: &'a Url,
    pub max_file_size: u64,
}

impl Interactor<DownloadPhotoInput<'_>> for &DownloadPhoto {
    type Output = MediaForUpload;
    type Err = DownloadMediaErrorKind;

    #[instrument(skip_all)]
    async fn execute(self, input: DownloadPhotoInput<'_>) -> Result<Self::Output, Self::Err> {
        let temp_dir = TempDir::with_prefix("ytdl-tg-bot-").map_err(Self::Err::TempDir)?;
        let mut deadline = Instant::now() + Duration::from_secs(proto::MEDIA_EXECUTION_LIMIT_SECS);
        let max_file_size = match self.node_router.max_file_size() {
            0 => input.max_file_size,
            limit => limit.min(input.max_file_size),
        };
        let request = DownloadRequest {
            url: input.webpage_url.to_string(),
            format_id: PHOTO_FORMAT_ID.to_owned(),
            raw_info_json: serde_json::json!({ "direct_url": input.photo_url }).to_string(),
            media_type: "photo".to_owned(),
            max_file_size,
            ..Default::default()
        };
        let session = start_download(
            input.outcome,
            &self.node_router,
            input.webpage_url.domain(),
            request,
            None,
            &mut deadline,
        )
        .await?;
        let (file, _) = build_downloaded_media(session, temp_dir, deadline);
        Ok(file)
    }
}

fn download_request(
    url: &Url,
    media_id: &str,
    sections: Option<&Sections>,
    format: &MediaFormat,
    raw: Option<RawMediaWithFormat>,
    max_file_size: u64,
) -> DownloadRequest {
    let exact_format = raw.is_none().then(|| ExactFormat {
        media_id: media_id.to_owned(),
        ext: format.ext.clone(),
        width: format.width,
        height: format.height,
        fps: format.fps,
        vcodec: format.vcodec.clone(),
        acodec: format.acodec.clone(),
        abr: format.abr,
    });
    DownloadRequest {
        url: url.as_str().to_owned(),
        format_id: format.format_id.clone(),
        raw_info_json: raw.unwrap_or_default(),
        section: sections.map(|sections| Section {
            start: sections.start,
            end: sections.end,
        }),
        max_file_size,
        exact_format,
        ..Default::default()
    }
}

async fn start_download(
    outcome: &ExecutionOutcome,
    node_router: &NodeRouter,
    domain: Option<&str>,
    request: DownloadRequest,
    progress_sender: Option<&mpsc::UnboundedSender<String>>,
    deadline: &mut Instant,
) -> Result<DownloadSession, DownloadMediaErrorKind> {
    if Instant::now() >= *deadline {
        // Earlier format attempts have ended; no new RPC may begin after the budget.
        return Err(DownloadErrorKind::MediaTimeout.into());
    }
    // The node streams progress while downloading and only sends `Meta` once the download
    // succeeds, so this resolves only after a usable file exists. Forward the pre-`Meta`
    // progress to the UI; a download failure returns here as an error instead of breaking
    // the upload that would otherwise have already started.
    let on_progress = |progress: String| {
        if let Some(sender) = progress_sender {
            let _ = sender.send(progress);
        }
    };
    download_media(node_router, outcome, domain, request, on_progress, deadline)
        .await
        .map_err(Into::into)
}

fn build_downloaded_media(session: DownloadSession, temp_dir: TempDir, deadline: Instant) -> (MediaForUpload, DownloadMeta) {
    let meta = session.meta().clone();
    let path = temp_dir.path().join(format!("media.{}", meta.ext));
    let (media_sender, media_receiver) = mpsc::channel(MEDIA_STREAM_CHANNEL_CAPACITY);
    let (thumb_sender, thumb_receiver) = mpsc::unbounded_channel();

    tokio::spawn(forward_download_stream(
        session,
        media_sender,
        meta.has_thumbnail.then_some(thumb_sender),
    ));

    let stream = MediaByteStream::new(ChannelByteStream::new(media_receiver));
    let thumb_stream = meta
        .has_thumbnail
        .then(|| MediaByteStream::new(ChannelByteStream::new(thumb_receiver)));

    (
        MediaForUpload {
            path,
            thumb_stream,
            temp_dir,
            stream,
            deadline,
        },
        meta,
    )
}

fn downloaded_format(mut format: MediaFormat, meta: &DownloadMeta) -> MediaFormat {
    format.ext.clone_from(&meta.ext);
    format.width = meta.width;
    format.height = meta.height;
    format
}

trait PollBytes: Send {
    fn poll_bytes(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, io::Error>>>;
}

impl PollBytes for mpsc::UnboundedReceiver<Result<Bytes, io::Error>> {
    fn poll_bytes(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, io::Error>>> {
        self.poll_recv(cx)
    }
}

impl PollBytes for mpsc::Receiver<Result<Bytes, io::Error>> {
    fn poll_bytes(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, io::Error>>> {
        self.poll_recv(cx)
    }
}

struct ChannelByteStream<R: PollBytes> {
    inner: Mutex<R>,
}

impl<R: PollBytes> ChannelByteStream<R> {
    fn new(receiver: R) -> Self {
        Self {
            inner: Mutex::new(receiver),
        }
    }
}

impl<R: PollBytes> Stream for ChannelByteStream<R> {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.lock().expect("Channel byte stream mutex poisoned").poll_bytes(cx)
    }
}

async fn forward_download_stream(
    mut session: DownloadSession,
    media_sender: mpsc::Sender<Result<Bytes, io::Error>>,
    mut thumb_sender: Option<mpsc::UnboundedSender<Result<Bytes, io::Error>>>,
) {
    loop {
        let event = tokio::select! {
            biased;
            () = media_sender.closed() => return,
            event = session.next_event() => event,
        };
        match event {
            Ok(Some(event)) => {
                if matches!(&event, DownloadEvent::Data(_)) {
                    // Thumbnail bytes precede media bytes; close that part before
                    // backpressure can block the media stream.
                    thumb_sender.take();
                }
                if let Err(err) = handle_download_event(event, &media_sender, thumb_sender.as_ref()).await {
                    let _ = media_sender.send(Err(err)).await;
                    return;
                }
            }
            Ok(None) => return,
            Err(err) => {
                let _ = media_sender.send(Err(io::Error::other(err))).await;
                return;
            }
        }
    }
}

async fn handle_download_event(
    event: DownloadEvent,
    media_sender: &mpsc::Sender<Result<Bytes, io::Error>>,
    thumb_sender: Option<&mpsc::UnboundedSender<Result<Bytes, io::Error>>>,
) -> Result<(), io::Error> {
    match event {
        DownloadEvent::Progress(_) => Ok(()),
        DownloadEvent::Data(data) => media_sender
            .send(Ok(data))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Media stream closed")),
        DownloadEvent::ThumbnailData(data) => thumb_sender
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Unexpected thumbnail stream"))?
            .send(Ok(data))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Thumbnail stream closed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn post_meta_progress_does_not_wait_for_an_upload_consumer() {
        let (sender, _receiver) = mpsc::channel(1);
        sender.send(Ok(Bytes::from_static(b"media"))).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(1),
            handle_download_event(
                DownloadEvent::Progress(serde_json::json!({"downloaded_bytes": 5}).to_string()),
                &sender,
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[tokio::test]
    async fn media_forwarding_waits_for_capacity_without_buffering_more_bytes() {
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(Ok(Bytes::from_static(b"first"))).await.unwrap();
        let forwarding = handle_download_event(DownloadEvent::Data(Bytes::from_static(b"second")), &sender, None);
        tokio::pin!(forwarding);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut forwarding).await.is_err());
        assert_eq!(receiver.recv().await.unwrap().unwrap(), Bytes::from_static(b"first"));
        forwarding.await.unwrap();
        assert_eq!(receiver.recv().await.unwrap().unwrap(), Bytes::from_static(b"second"));
    }
}
