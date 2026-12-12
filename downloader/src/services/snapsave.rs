use std::{collections::HashSet, time::Duration};

use snapsave_parser::{SnapSave, SnapSaveDownloaderData};
use tracing::warn;
use url::Url;

use crate::{config::SnapsaveConfig, services::domain_replacer::MediaKind};

const RESOLVE_TIMEOUT_SECS: u64 = 30;

pub struct ResolvedMedia {
    pub photo: bool,
    pub album_index: Option<usize>,
    pub url: Url,
    pub thumbnail: Option<Url>,
}

pub enum SnapsaveOutcome {
    Resolved(Vec<ResolvedMedia>),
    WrongKind,
    Unavailable,
}

#[derive(Clone)]
pub struct SnapsaveResolver {
    enabled: bool,
    proxy: Option<String>,
}

impl SnapsaveResolver {
    #[must_use]
    pub fn new(cfg: &SnapsaveConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            proxy: cfg.proxy.as_deref().map(ToOwned::to_owned),
        }
    }

    #[must_use]
    pub fn is_supported(&self, url: &Url) -> bool {
        self.enabled && is_instagram_or_facebook(url)
    }

    pub async fn resolve(&self, url: &Url, kind: MediaKind, allow_mixed_album: bool) -> SnapsaveOutcome {
        let Some(data) = self.resolve_post(url).await else {
            return SnapsaveOutcome::Unavailable;
        };

        resolve_items(data, kind, allow_mixed_album)
    }

    pub async fn resolve_post(&self, url: &Url) -> Option<SnapSaveDownloaderData> {
        if !self.enabled {
            return None;
        }

        let target = url.to_string();
        let proxy = self.proxy.clone();

        let resolved = tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
            let timeout_target = target.clone();
            let result = runtime.block_on(tokio::time::timeout(Duration::from_secs(RESOLVE_TIMEOUT_SECS), async move {
                let snap = match proxy.as_deref() {
                    Some(proxy) => SnapSave::with_proxy(proxy),
                    None => SnapSave::new(),
                }
                .map_err(|err| warn!(url = %target, %err, "Failed to build snapsave parser"))
                .ok()?;
                match snap.download(&target, None).await {
                    Ok(data) => Some(data),
                    Err(err) => {
                        warn!(url = %target, %err, "Snapsave resolve failed");
                        None
                    }
                }
            }));
            if let Ok(result) = result {
                result
            } else {
                warn!(url = %timeout_target, "Snapsave resolve timed out");
                None
            }
        })
        .await;

        resolved.ok().flatten()
    }
}

fn is_instagram_or_facebook(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.strip_prefix("www.").unwrap_or(host);
    host == "instagram.com"
        || host.ends_with(".instagram.com")
        || host == "instagr.am"
        || host == "facebook.com"
        || host.ends_with(".facebook.com")
        || host == "fb.watch"
}

pub(crate) fn resolve_items(data: SnapSaveDownloaderData, kind: MediaKind, allow_mixed_album: bool) -> SnapsaveOutcome {
    let mut urls = HashSet::new();
    let mixed = (2..=proto::MAX_MEDIA_GROUP).contains(&data.media.len())
        && data.media.iter().any(|item| item.r#type.as_deref() == Some("image"))
        && data.media.iter().any(|item| item.r#type.as_deref() == Some("video"))
        && data.media.iter().all(|item| {
            item.resolution.is_none()
                && item.should_render != Some(true)
                && matches!(item.r#type.as_deref(), Some("image" | "video"))
                && item
                    .url
                    .as_deref()
                    .and_then(|url| Url::parse(url).ok())
                    .is_some_and(|url| matches!(url.scheme(), "http" | "https") && urls.insert(url))
        });
    let include_all = mixed && allow_mixed_album && !matches!(kind, MediaKind::Audio);
    let wanted_type = if matches!(kind, MediaKind::Photo) { "image" } else { "video" };
    let preview = data.preview.as_deref().and_then(|preview| Url::parse(preview).ok());
    let items: Vec<ResolvedMedia> = data
        .media
        .into_iter()
        .enumerate()
        .filter(|(_, media)| media.should_render != Some(true))
        .filter(|(_, media)| include_all || media.r#type.as_deref() == Some(wanted_type))
        .filter_map(|(index, media)| {
            let url = Url::parse(media.url.as_deref()?).ok()?;
            let thumbnail = media
                .thumbnail
                .as_deref()
                .and_then(|thumbnail| Url::parse(thumbnail).ok())
                .or_else(|| preview.clone());
            Some(ResolvedMedia {
                url,
                thumbnail,
                photo: media.r#type.as_deref() == Some("image"),
                album_index: mixed.then_some(index + 1),
            })
        })
        .collect();

    if items.is_empty() {
        SnapsaveOutcome::WrongKind
    } else {
        SnapsaveOutcome::Resolved(items)
    }
}
