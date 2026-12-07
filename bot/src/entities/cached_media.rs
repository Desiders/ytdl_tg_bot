use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    entities::MediaFormat,
    value_objects::{MediaType, SelectedFormat},
};

#[derive(Debug, Clone)]
pub struct CachedMedia {
    pub id: Uuid,
    pub url: String,
    pub audio_language: String,
    pub max_file_size: i64,
    pub title: Option<String>,
    pub description: Option<String>,
    pub updated_at: OffsetDateTime,
    pub formats: Vec<CachedMediaFormat>,
}

#[derive(Debug, Clone)]
pub struct CachedMediaFormat {
    pub id: i64,
    pub media_type: MediaType,
    pub format: MediaFormat,
}

impl CachedMediaFormat {
    pub fn selected_format(&self) -> Option<SelectedFormat> {
        SelectedFormat::new(&self.format, self.media_type)
    }
}
