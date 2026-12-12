use serde::{Deserialize, Serialize};
use url::Url;

use crate::{entities::MediaFormat, value_objects::MediaType};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectedMedia {
    pub media_format_id: i64,
    pub source_id: String,
    pub source_url: Url,
    pub title: Option<String>,
    pub description: Option<String>,
    pub uploader: Option<String>,
    pub format: SelectedFormat,
}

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
            MediaType::Video => {
                format.vcodec.as_deref() != Some("none")
                    && format.width.is_none_or(|width| width > 0)
                    && format.height.is_none_or(|height| height > 0)
            }
            MediaType::Audio => format.acodec.as_deref() != Some("none"),
            MediaType::Photo => false,
        };
        if !valid || format.format_id.is_empty() || format.ext.is_empty() {
            return None;
        }
        Some(format.into())
    }

    pub fn matches_video_output(&self, format: &MediaFormat) -> bool {
        self.ext == format.ext
            && self.width.is_none_or(|width| format.width == Some(width))
            && self.height.is_none_or(|height| format.height == Some(height))
    }
}

impl From<&MediaFormat> for SelectedFormat {
    fn from(format: &MediaFormat) -> Self {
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
}

impl From<&SelectedFormat> for MediaFormat {
    fn from(format: &SelectedFormat) -> Self {
        Self {
            id: None,
            format_id: format.format_id.clone(),
            format_note: None,
            ext: format.ext.clone(),
            width: format.width,
            height: format.height,
            fps: format.fps,
            vcodec: format.vcodec.clone(),
            acodec: format.acodec.clone(),
            abr: format.abr,
            aspect_ratio: None,
            filesize_approx: None,
        }
    }
}
