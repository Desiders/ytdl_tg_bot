use super::sea_orm_active_enums::MediaType;
use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "media_formats")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique_key = "idx_media_formats_media_format")]
    pub media_id: Uuid,
    #[sea_orm(unique_key = "idx_media_formats_media_format")]
    pub format_id: String,
    #[sea_orm(unique_key = "idx_media_formats_media_format")]
    pub media_type: MediaType,
    pub position: i32,
    pub ext: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: Option<f64>,
    pub abr: Option<f64>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub filesize_approx: Option<i64>,
    #[sea_orm(belongs_to, from = "media_id", to = "id", on_update = "Cascade", on_delete = "Cascade")]
    pub media: HasOne<super::media::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
