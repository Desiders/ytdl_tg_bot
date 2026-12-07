use serde::{Deserialize, Serialize};

use crate::{entities::MediaFormat, value_objects::MediaType};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelectedFormat {
    pub format_id: String,
    ext: String,
    width: Option<i64>,
    height: Option<i64>,
    fps: Option<f64>,
    vcodec: Option<String>,
    acodec: Option<String>,
    abr: Option<f64>,
}

impl SelectedFormat {
    pub fn new(format: &MediaFormat, media_type: MediaType) -> Option<Self> {
        let valid = match media_type {
            MediaType::Video => matches!((format.width, format.height), (Some(width), Some(height)) if width > 0 && height > 0),
            MediaType::Audio => format.acodec.as_deref() != Some("none"),
            MediaType::Photo => false,
        };
        if !valid || format.format_id.is_empty() || format.ext.is_empty() {
            return None;
        }
        Some(Self::from_media_format(format))
    }

    fn from_media_format(format: &MediaFormat) -> Self {
        Self {
            format_id: format.format_id.clone(),
            ext: format.ext.clone(),
            width: format.width,
            height: format.height,
            fps: format.fps.filter(|fps| fps.is_finite() && *fps > 0.0),
            vcodec: format.vcodec.clone(),
            acodec: format.acodec.clone(),
            abr: format.abr.filter(|abr| abr.is_finite() && *abr > 0.0),
        }
    }

    pub fn matches_source(&self, format: &MediaFormat) -> bool {
        *self == Self::from_media_format(format)
    }

    pub fn matches_video_output(&self, format: &MediaFormat) -> bool {
        self.ext == format.ext && self.width == format.width && self.height == format.height
    }

    pub fn cache_key(&self) -> String {
        serde_json::to_string(self).expect("Can serialize a selected format")
    }
}
