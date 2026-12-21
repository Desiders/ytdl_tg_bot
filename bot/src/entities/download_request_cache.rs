use crate::value_objects::MediaType;
use sha2::{Digest as _, Sha256};
use url::Url;

#[derive(Debug, Clone)]
pub struct DownloadRequestKey {
    pub url: Url,
    pub options: String,
}

impl DownloadRequestKey {
    pub fn digest(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.url.as_str());
        digest.update([0]);
        digest.update(self.options.as_bytes());
        format!("{:x}", digest.finalize())
    }
}

pub struct DownloadRequestSource<'a> {
    pub key: &'a DownloadRequestKey,
    pub source_id: &'a str,
    pub source_url: &'a Url,
}

pub struct CachedDownload<'a> {
    pub source: DownloadRequestSource<'a>,
    pub file_id: &'a str,
    pub media_type: MediaType,
    pub description: Option<&'a str>,
}

pub struct CachedRequestMedia {
    pub file_id: String,
    pub media_type: MediaType,
    pub source_id: String,
    pub source_url: String,
    pub description: Option<String>,
}
