pub mod domain_replacer;
pub mod ffmpeg;
pub mod gallery_dl;
pub(crate) mod photo;
pub mod snapsave;
pub mod songrec;
pub mod spotdl;
pub mod thumbnail;
pub mod user_agent;
pub mod ytdl;

pub use domain_replacer::DomainReplacer;
pub use ffmpeg::{download_and_convert, extract_audio, probe_video, remux_copy, render_slideshow};
pub use snapsave::SnapsaveResolver;
pub use songrec::SongRecognizer;
pub use spotdl::SpotdlResolver;
pub(crate) use thumbnail::embed_thumbnail;
pub use user_agent::UserAgentResolver;
