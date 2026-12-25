use crate::{
    database::models::downloaded_media::Model,
    entities::{display_media_title, title_matches_description, MediaDescription},
    value_objects::MediaType,
};

use time::OffsetDateTime;

#[derive(Debug)]
pub struct DownloadedMedia {
    pub file_id: String,
    pub id: String,
    pub display_id: Option<String>,
    pub title: Option<String>,
    pub title_is_generated: bool,
    pub description: Option<MediaDescription>,
    pub media_format_id: Option<i64>,
    pub domain: Option<String>,
    pub media_type: MediaType,
    pub created_at: OffsetDateTime,
    pub audio_language: Option<String>,
    pub crop_start_time: Option<i32>,
    pub crop_end_time: Option<i32>,
}

impl DownloadedMedia {
    pub fn display_title(&self) -> Option<&str> {
        if self.title_is_generated {
            return None;
        }
        display_media_title(
            self.title.as_deref(),
            self.description.as_ref().map(|description| description.text.as_str()),
        )
    }
}

#[derive(Debug)]
pub struct DownloadedMediaCount {
    pub count: i64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MediaCountsByType([i64; 3]);

impl MediaCountsByType {
    fn index(media_type: MediaType) -> usize {
        match media_type {
            MediaType::Video => 0,
            MediaType::Audio => 1,
            MediaType::Photo => 2,
        }
    }

    pub fn get(self, media_type: MediaType) -> i64 {
        self.0[Self::index(media_type)]
    }

    pub fn set(&mut self, media_type: MediaType, count: i64) {
        self.0[Self::index(media_type)] = count;
    }

    pub fn total(self) -> i64 {
        self.0.into_iter().sum()
    }
}

#[derive(Debug)]
pub struct DownloadedMediaByDomainCount {
    pub domain: String,
    pub count: i64,
}

#[derive(Debug)]
pub struct DownloadedMediaStats {
    pub last_day: DownloadedMediaCount,
    pub last_week: DownloadedMediaCount,
    pub last_month: DownloadedMediaCount,
    pub total: DownloadedMediaCount,
}

impl From<Model> for DownloadedMedia {
    fn from(
        Model {
            file_id,
            id,
            display_id,
            title,
            title_is_generated,
            description,
            description_is_post_text,
            media_format_id,
            domain,
            media_type,
            created_at,
            audio_language,
            crop_start_time,
            crop_end_time,
            ..
        }: Model,
    ) -> Self {
        let title_is_generated = title_is_generated
            || description.as_deref().is_some_and(|text| {
                MediaDescription::is_generated_text(text) && title.as_deref().is_some_and(|title| title_matches_description(title, text))
            });
        Self {
            file_id,
            id,
            display_id,
            title,
            title_is_generated,
            description: description.and_then(|text| MediaDescription::from_source(text, description_is_post_text)),
            media_format_id,
            domain,
            media_type: media_type.into(),
            created_at,
            audio_language,
            crop_start_time,
            crop_end_time,
        }
    }
}
