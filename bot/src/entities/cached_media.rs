use uuid::Uuid;

use crate::{entities::MediaFormat, value_objects::MediaType};

#[derive(Debug, Clone)]
pub struct CachedMedia {
    pub id: Uuid,
    pub url: String,
    pub source_id: String,
    pub source_url: String,
    pub audio_language: String,
    pub max_file_size: i64,
    pub title: Option<String>,
    pub description: Option<String>,
    pub uploader: Option<String>,
    pub formats: Vec<CachedMediaFormat>,
}

#[derive(Debug, Clone)]
pub struct CachedMediaFormat {
    pub id: i64,
    pub media_type: MediaType,
    pub format: MediaFormat,
}
