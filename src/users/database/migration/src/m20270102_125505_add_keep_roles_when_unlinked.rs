use sea_orm_migration::{prelude::*, schema::*};

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20270102_125505_add_keep_roles_when_unlinked"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(User::Table)
                    .add_column(boolean(User::KeepRolesWhenUnlinked).default(false))
                    .take(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter().table(User::Table).drop_column(User::KeepRolesWhenUnlinked).take(),
            )
            .await
    }
}

#[derive(Iden)]
pub enum User {
    Table,
    KeepRolesWhenUnlinked,
}
