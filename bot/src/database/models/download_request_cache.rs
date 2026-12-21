use sea_orm::entity::prelude::{ActiveModelBehavior, DeriveEntityModel, DerivePrimaryKey, EntityTrait, EnumIter, PrimaryKeyTrait};

use super::sea_orm_active_enums::MediaType;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "download_request_cache")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub key: String,
    pub url: String,
    pub options: String,
    pub file_id: String,
    pub media_type: MediaType,
    pub source_id: String,
    pub source_url: String,
    pub description: Option<String>,
}

#[derive(Copy, Clone, Debug, sea_orm::EnumIter, sea_orm::DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
