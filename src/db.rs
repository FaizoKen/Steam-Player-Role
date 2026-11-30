use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

pub async fn create_pool(database_url: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(8)
        .min_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .idle_timeout(std::time::Duration::from_secs(600))
        .connect(database_url)
        .await
        .expect("Failed to connect to PostgreSQL")
}

pub async fn run_migrations(pool: &PgPool) {
    sqlx::raw_sql(include_str!("../migrations/001_initial_schema.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 001");

    sqlx::raw_sql(include_str!("../migrations/002_user_cache.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 002");

    sqlx::raw_sql(include_str!("../migrations/003_library_visibility.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 003");

    sqlx::raw_sql(include_str!("../migrations/004_publisher_ownership.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 004");

    sqlx::raw_sql(include_str!("../migrations/005_quota_and_scale.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 005");

    sqlx::raw_sql(include_str!("../migrations/006_config_version.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 006");

    sqlx::raw_sql(include_str!("../migrations/007_held_rechecks.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 007");

    sqlx::raw_sql(include_str!("../migrations/008_playtime_events.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 008");

    sqlx::raw_sql(include_str!("../migrations/009_playtest_support.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 009");

    sqlx::raw_sql(include_str!("../migrations/010_publisher_playtime.sql"))
        .execute(pool)
        .await
        .expect("Failed to run migration 010");
}
