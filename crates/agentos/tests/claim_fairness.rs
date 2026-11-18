//! The dispatcher's fairness rules, tested deterministically against a real database.
//!
//! Two properties matter and neither is observable from the HTTP surface without
//! timing luck, so they are asserted here by calling `claim_run` directly:
//!
//!   1. an app never exceeds `config.limits.max_concurrent_runs`;
//!   2. when one app is saturated, the next claim goes to a different app
//!      (the "one batch starves every chat" bug, ARCHITECTURE_STAGES.md §2).
//!
//! Each test creates its own scratch database from `DATABASE_ADMIN_URL`: `claim_run`
//! is global by design, so a shared database with leftover runs would make the
//! assertions depend on whatever else is in it. Skipped when the URL is unset, so
//! `cargo test` still works on a laptop without a database.

use sqlx::PgPool;
use uuid::Uuid;

/// Creates `agentos_t_<8 hex>`, migrates it, returns the pool and the database name.
async fn scratch_db() -> Option<(PgPool, String)> {
    let admin_url = std::env::var("DATABASE_ADMIN_URL").ok()?;
    let admin = PgPool::connect(&admin_url).await.ok()?;
    let name = format!("agentos_t_{}", &Uuid::new_v4().simple().to_string()[..8]);
    sqlx::query(&format!("create database {name}"))
        .execute(&admin)
        .await
        .ok()?;

    let url = with_database(&admin_url, &name);
    let pool = PgPool::connect(&url).await.expect("connect scratch db");
    agentos::db::migrate(&pool, None).await.expect("migrate");
    admin.close().await;
    Some((pool, name))
}

async fn drop_scratch(name: &str) {
    let Ok(admin_url) = std::env::var("DATABASE_ADMIN_URL") else {
        return;
    };
    let Ok(admin) = PgPool::connect(&admin_url).await else {
        return;
    };
    let _ = sqlx::query(&format!(
        "select pg_terminate_backend(pid) from pg_stat_activity where datname = '{name}'"
    ))
    .execute(&admin)
    .await;
    let _ = sqlx::query(&format!("drop database if exists {name}"))
        .execute(&admin)
        .await;
    admin.close().await;
}

fn with_database(url: &str, name: &str) -> String {
    match url.split_once('?') {
        Some((base, query)) => format!("{}/{name}?{query}", base.rsplit_once('/').unwrap().0),
        None => format!("{}/{name}", url.rsplit_once('/').unwrap().0),
    }
}

async fn app_with_cap(pool: &PgPool, slug: &str, cap: Option<i32>) -> Uuid {
    let id: Uuid = sqlx::query_scalar(
        "insert into apps (name, slug, publishable_key, secret_key_hash, secret_key_prefix)
         values ($1, $2, $3, 'test-hash', 'sk_test_test')
         returning id",
    )
    .bind(format!("fairness {slug}"))
    .bind(slug)
    .bind(format!("pk_test_{slug}"))
    .fetch_one(pool)
    .await
    .expect("insert app");

    let config = match cap {
        Some(cap) => serde_json::json!({ "limits": { "max_concurrent_runs": cap } }),
        None => serde_json::json!({}),
    };
    sqlx::query("update apps set config = $2 where id = $1")
        .bind(id)
        .bind(&config)
        .execute(pool)
        .await
        .expect("set config");
    id
}

async fn user_of(pool: &PgPool, app_id: Uuid, external: &str) -> Uuid {
    sqlx::query_scalar("insert into users (app_id, external_id) values ($1, $2) returning id")
        .bind(app_id)
        .bind(external)
        .fetch_one(pool)
        .await
        .expect("insert user")
}

async fn queued_run(pool: &PgPool, app_id: Uuid, user_id: Uuid) -> Uuid {
    sqlx::query_scalar(
        "insert into runs (app_id, user_id, workflow) values ($1,$2,'chat') returning id",
    )
    .bind(app_id)
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("insert run")
}

async fn claim(pool: &PgPool) -> Option<(Uuid, Uuid)> {
    sqlx::query_as("select run_id, app_id from claim_run('fairness-test', 30)")
        .fetch_optional(pool)
        .await
        .expect("claim_run")
}

#[tokio::test]
async fn a_saturated_app_does_not_starve_another() {
    let Some((pool, db)) = scratch_db().await else {
        eprintln!("skipping: DATABASE_ADMIN_URL unset");
        return;
    };

    let a = app_with_cap(&pool, "fairness-a", Some(1)).await;
    let b = app_with_cap(&pool, "fairness-b", None).await;
    let ua = user_of(&pool, a, "fair-a-user").await;
    let ub = user_of(&pool, b, "fair-b-user").await;

    // A has a backlog and a cap of one; B has a single run behind it.
    let _a1 = queued_run(&pool, a, ua).await;
    let _a2 = queued_run(&pool, a, ua).await;
    let b1 = queued_run(&pool, b, ub).await;

    let first = claim(&pool).await.expect("first claim");
    assert_eq!(first.1, a, "oldest run belongs to A and A is under its cap");

    // A is now at its cap of 1, so the next claim must leave A alone.
    let second = claim(&pool).await.expect("second claim");
    assert_eq!(second.1, b, "A is saturated: the dispatcher must serve B");
    assert_eq!(second.0, b1, "B's only run is the one that should start");

    // A is capped and B has nothing else queued.
    assert!(
        claim(&pool).await.is_none(),
        "with A at cap 1 and B at cap 8 there is no third claim"
    );

    pool.close().await;
    drop_scratch(&db).await;
}

#[tokio::test]
async fn an_expired_lease_frees_the_cap_slot() {
    let Some((pool, db)) = scratch_db().await else {
        eprintln!("skipping: DATABASE_ADMIN_URL unset");
        return;
    };

    let a = app_with_cap(&pool, "fairness-c", Some(1)).await;
    let ua = user_of(&pool, a, "fair-c-user").await;
    let run = queued_run(&pool, a, ua).await;

    let claimed = claim(&pool).await.expect("claim the only run");
    assert_eq!(claimed.0, run);
    assert!(
        claim(&pool).await.is_none(),
        "a live lease occupies the single slot"
    );

    // The worker died: the lease is stale, and the same run must come back.
    sqlx::query("update runs set lease_expires_at = now() - interval '5 minutes' where id = $1")
        .bind(run)
        .execute(&pool)
        .await
        .expect("expire lease");

    let reclaimed = claim(&pool).await.expect("expired lease is claimable");
    assert_eq!(
        reclaimed.0, run,
        "the expired lease is the work queue entry"
    );

    pool.close().await;
    drop_scratch(&db).await;
}
