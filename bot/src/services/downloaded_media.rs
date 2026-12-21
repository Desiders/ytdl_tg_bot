use crate::{
    config::RandomCmdConfig,
    database::TxManager,
    entities::{
        download_request_cache::{CachedDownload, DownloadRequestKey, DownloadRequestSource},
        language::Language,
        ChatStats, Domains, DownloadedMedia, DownloadedMediaStats, Sections,
    },
    errors::ErrorKind,
    interactors::Interactor,
    value_objects::MediaType,
};

use psl::Psl as _;
use std::{collections::HashSet, convert::Infallible, sync::Arc};
use time::OffsetDateTime;
use tracing::{info, instrument, warn};
use url::Host;

pub struct AddMediaInput<'a> {
    pub file_id: String,
    pub id: String,
    pub display_id: Option<String>,
    pub description: Option<String>,
    pub media_format_id: Option<i64>,
    pub domain: Option<String>,
    pub audio_language: Language,
    pub sections: Option<Sections>,
    pub overwrite_cache: bool,
    pub request: Option<DownloadRequestSource<'a>>,
}

pub struct AddVideo {
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl AddVideo {
    #[must_use]
    pub const fn new(tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { tx_manager }
    }
}

impl Interactor<AddMediaInput<'_>> for &AddVideo {
    type Output = ();
    type Err = ErrorKind<Infallible>;

    #[instrument(skip_all, fields(%id, ?display_id, ?domain))]
    async fn execute(
        self,
        AddMediaInput {
            file_id,
            id,
            display_id,
            description,
            media_format_id,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            request,
        }: AddMediaInput<'_>,
    ) -> Result<Self::Output, Self::Err> {
        let normalized_domain = domain.map(|domain| domain.trim_start_matches("www.").to_owned());
        let media = DownloadedMedia {
            file_id,
            id,
            display_id,
            description,
            media_format_id,
            domain: normalized_domain,
            media_type: MediaType::Video,
            created_at: OffsetDateTime::now_utc(),
            audio_language: audio_language.language,
            crop_start_time: sections.as_ref().and_then(|val| val.start),
            crop_end_time: sections.as_ref().and_then(|val| val.end),
        };
        add_media(&**self.tx_manager, media, overwrite_cache, request).await
    }
}

pub struct AddAudio {
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl AddAudio {
    #[must_use]
    pub const fn new(tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { tx_manager }
    }
}

impl Interactor<AddMediaInput<'_>> for &AddAudio {
    type Output = ();
    type Err = ErrorKind<Infallible>;

    #[instrument(skip_all, fields(%id, ?display_id, ?domain))]
    async fn execute(
        self,
        AddMediaInput {
            file_id,
            id,
            display_id,
            description,
            media_format_id,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            request,
        }: AddMediaInput<'_>,
    ) -> Result<Self::Output, Self::Err> {
        let normalized_domain = domain.map(|domain| domain.trim_start_matches("www.").to_owned());
        let media = DownloadedMedia {
            file_id,
            id,
            display_id,
            description,
            media_format_id,
            domain: normalized_domain,
            media_type: MediaType::Audio,
            created_at: OffsetDateTime::now_utc(),
            audio_language: audio_language.language,
            crop_start_time: sections.as_ref().and_then(|val| val.start),
            crop_end_time: sections.as_ref().and_then(|val| val.end),
        };
        add_media(&**self.tx_manager, media, overwrite_cache, request).await
    }
}

pub struct AddPhoto {
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl AddPhoto {
    #[must_use]
    pub const fn new(tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { tx_manager }
    }
}

impl Interactor<AddMediaInput<'_>> for &AddPhoto {
    type Output = ();
    type Err = ErrorKind<Infallible>;

    #[instrument(skip_all, fields(%id, ?display_id, ?domain))]
    async fn execute(
        self,
        AddMediaInput {
            file_id,
            id,
            display_id,
            description,
            media_format_id,
            domain,
            audio_language,
            sections,
            overwrite_cache,
            request,
        }: AddMediaInput<'_>,
    ) -> Result<Self::Output, Self::Err> {
        let normalized_domain = domain.map(|domain| domain.trim_start_matches("www.").to_owned());
        let media = DownloadedMedia {
            file_id,
            id,
            display_id,
            description,
            media_format_id,
            domain: normalized_domain,
            media_type: MediaType::Photo,
            created_at: OffsetDateTime::now_utc(),
            audio_language: audio_language.language,
            crop_start_time: sections.as_ref().and_then(|val| val.start),
            crop_end_time: sections.as_ref().and_then(|val| val.end),
        };
        add_media(&**self.tx_manager, media, overwrite_cache, request).await
    }
}

async fn add_media(
    tx_manager: &dyn TxManager,
    media: DownloadedMedia,
    overwrite_cache: bool,
    request: Option<DownloadRequestSource<'_>>,
) -> Result<(), ErrorKind<Infallible>> {
    let tx = tx_manager.begin().await?;
    let outcome = {
        let repo = tx.downloaded_media_repo();
        async {
            if let Some(source) = request {
                repo.remember_request(CachedDownload {
                    source,
                    file_id: &media.file_id,
                    media_type: media.media_type,
                    description: media.description.as_deref(),
                })
                .await?;
            }
            if overwrite_cache {
                repo.insert_or_replace(media).await
            } else {
                repo.insert_or_ignore(media).await
            }
        }
        .await
    };
    if let Err(err) = outcome {
        let _ = tx.rollback().await;
        return Err(err);
    }
    info!("Downloaded media added");

    tx.commit().await?;
    Ok(())
}

pub async fn remember_request(tx_manager: &dyn TxManager, media: CachedDownload<'_>) {
    let result: Result<(), ErrorKind<Infallible>> = async {
        let tx = tx_manager.begin().await?;
        tx.downloaded_media_repo().remember_request(media).await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    if let Err(err) = result {
        warn!(%err, "Save download request cache error");
    }
}

pub async fn forget_request(tx_manager: &dyn TxManager, key: &DownloadRequestKey) {
    let result: Result<(), ErrorKind<Infallible>> = async {
        let tx = tx_manager.begin().await?;
        tx.downloaded_media_repo().forget_request(key).await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    if let Err(err) = result {
        warn!(%err, "Clear download request cache error");
    }
}

pub struct GetRandomMediaInput<'a> {
    pub limit: u64,
    pub domains: Option<&'a Domains>,
}

// Config domains are the whitelist: an explicit `domains=` param can only narrow it, never extend it.
fn whitelisted_domains(cfg: &RandomCmdConfig, requested: Option<&Domains>) -> Vec<String> {
    match requested {
        Some(requested) if !requested.domains.is_empty() => requested
            .domains
            .iter()
            .map(|domain| domain.trim_start_matches("www.").to_owned())
            .filter(|domain| cfg.domains.contains(domain))
            .collect(),
        _ => cfg.domains.clone(),
    }
}

pub struct GetRandomVideo {
    cfg: Arc<RandomCmdConfig>,
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl GetRandomVideo {
    #[must_use]
    pub const fn new(cfg: Arc<RandomCmdConfig>, tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { cfg, tx_manager }
    }
}

impl Interactor<GetRandomMediaInput<'_>> for &GetRandomVideo {
    type Output = Vec<DownloadedMedia>;
    type Err = ErrorKind<Infallible>;

    #[instrument(skip_all, fields(%limit, ?domains))]
    async fn execute(self, GetRandomMediaInput { limit, domains }: GetRandomMediaInput<'_>) -> Result<Self::Output, Self::Err> {
        let media = self
            .tx_manager
            .downloaded_media_reader()
            .get_random(limit, MediaType::Video, &whitelisted_domains(&self.cfg, domains))
            .await?;
        info!(len = media.len(), ?media, "Got random video");

        Ok(media)
    }
}

pub struct GetRandomAudio {
    cfg: Arc<RandomCmdConfig>,
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl GetRandomAudio {
    #[must_use]
    pub const fn new(cfg: Arc<RandomCmdConfig>, tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { cfg, tx_manager }
    }
}

impl Interactor<GetRandomMediaInput<'_>> for &GetRandomAudio {
    type Output = Vec<DownloadedMedia>;
    type Err = ErrorKind<Infallible>;

    #[instrument(skip_all, fields(%limit, ?domains))]
    async fn execute(self, GetRandomMediaInput { limit, domains }: GetRandomMediaInput<'_>) -> Result<Self::Output, Self::Err> {
        let media = self
            .tx_manager
            .downloaded_media_reader()
            .get_random(limit, MediaType::Audio, &whitelisted_domains(&self.cfg, domains))
            .await?;
        info!(len = media.len(), "Got random audio");

        Ok(media)
    }
}

pub struct GetSourceCount {
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl GetSourceCount {
    #[must_use]
    pub const fn new(tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { tx_manager }
    }

    pub async fn execute(&self) -> Result<usize, ErrorKind<Infallible>> {
        let domains = self.tx_manager.downloaded_media_reader().get_domains().await?;
        Ok(domains
            .iter()
            .filter_map(|domain| source_host(domain))
            .collect::<HashSet<_>>()
            .len())
    }
}

fn source_host(host: &str) -> Option<String> {
    let host = Host::parse(host.trim().trim_end_matches('.')).ok()?;
    Some(match host {
        Host::Domain(domain) => registrable_domain(&domain).unwrap_or(&domain).to_owned(),
        ip => ip.to_string(),
    })
}

fn registrable_domain(host: &str) -> Option<&str> {
    let mut suffix = psl::List.suffix(host.as_bytes())?;
    // Group private hosting suffixes with their parent site.
    while suffix.typ() == Some(psl::Type::Private) {
        let (_, parent) = std::str::from_utf8(suffix.as_bytes()).ok()?.split_once('.')?;
        suffix = psl::List.suffix(parent.as_bytes())?;
    }
    let suffix_start = host.len() - suffix.as_bytes().len();
    let name = host[..suffix_start].strip_suffix('.')?;
    let domain_start = name.rfind('.').map_or(0, |dot| dot + 1);
    Some(&host[domain_start..])
}

pub struct GetStats {
    tx_manager: Arc<Box<dyn TxManager>>,
}

impl GetStats {
    #[must_use]
    pub const fn new(tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { tx_manager }
    }
}

pub struct GetStatsInput {
    pub top_domains_limit: u64,
}

impl Interactor<GetStatsInput> for &GetStats {
    type Output = (DownloadedMediaStats, ChatStats);
    type Err = ErrorKind<Infallible>;

    #[instrument(skip_all)]
    async fn execute(self, GetStatsInput { top_domains_limit }: GetStatsInput) -> Result<Self::Output, Self::Err> {
        let media_stats = self.tx_manager.downloaded_media_reader().get_stats(top_domains_limit).await?;
        info!(?media_stats, "Got media stats");

        let chat_stats = self.tx_manager.chat_reader().get_stats().await?;
        info!(?chat_stats, "Got chat stats");

        Ok((media_stats, chat_stats))
    }
}
