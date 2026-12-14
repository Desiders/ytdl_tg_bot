#![allow(
    clippy::default_trait_access,
    clippy::doc_markdown,
    clippy::missing_errors_doc,
    clippy::too_many_lines
)]

pub const MAX_MEDIA_GROUP: usize = 10;
pub const PHOTO_FORMAT_ID: &str = "photo";

/// Total budget for native post metadata before automatic media delivery.
pub const POST_INFO_TIMEOUT_SECS: u64 = 4;

/// Hard total budget for one admitted media execution, including streaming.
pub const MEDIA_EXECUTION_LIMIT_SECS: u64 = 360;
/// Generated slideshows already carry the post text from the photo extractor.
pub const SLIDESHOW_FORMAT_PREFIX: &str = "slideshow-";
/// A selected native format disappeared before execution started.
pub const FORMAT_UNAVAILABLE: &str = "Requested format is unavailable";
pub const DOWNLOAD_TIMEOUT: &str = "Download exceeded emergency execution limit";
pub const VIDEO_NOT_FOUND: &str = "No video stream found";
pub const AUDIO_NOT_FOUND: &str = "No audio stream found";
pub const LIVESTREAM_UNSUPPORTED: &str = "Livestream downloads are not supported";
pub const FILE_SIZE_LIMIT_HEADER: &str = "x-file-size-limit";
pub const FILE_TOO_LARGE: &str = "File exceeds max file size";
pub const NO_FORMATS_FIT: &str = "No downloadable formats fit max file size";
pub const AUTHENTICATION_REQUIRED: &str = "Authentication required";
pub const GEO_RESTRICTED: &str = "Geo restricted";
/// Set only on a downloader stream error after its execution future has ended.
pub const TERMINAL_DOWNLOAD_STATUS_HEADER: &str = "x-download-terminal";
/// The only pre-admission `RESOURCE_EXHAUSTED` response that permits node failover.
pub const NODE_CAPACITY_REJECTION_MESSAGE: &str = "Node is at capacity";

pub mod downloader {
    #[allow(clippy::all)]
    mod generated {
        tonic::include_proto!("downloader");
    }

    pub use generated::*;
}
