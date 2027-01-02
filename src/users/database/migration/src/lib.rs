pub use sea_orm_migration::prelude::*;

mod m20250802_000001_initial;
mod m20250829_161555_add_uident;
mod m20250910_214142_add_discord_id;
mod m20251102_125351_add_blacklisted_levels;
mod m20260326_172649_add_player_counts;
mod m20260509_135918_add_uident_whitelist;
mod m20260902_182500_add_name_whitelist;
mod m20270102_125505_add_keep_roles_when_unlinked;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20250802_000001_initial::Migration),
            Box::new(m20250829_161555_add_uident::Migration),
            Box::new(m20250910_214142_add_discord_id::Migration),
            Box::new(m20251102_125351_add_blacklisted_levels::Migration),
            Box::new(m20260326_172649_add_player_counts::Migration),
            Box::new(m20260509_135918_add_uident_whitelist::Migration),
            Box::new(m20260902_182500_add_name_whitelist::Migration),
            Box::new(m20270102_125505_add_keep_roles_when_unlinked::Migration),
        ]
    }
}
