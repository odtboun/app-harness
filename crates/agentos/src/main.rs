use std::sync::Arc;

use clap::{Parser, Subcommand};
use serde_json::json;

#[derive(Parser)]
#[command(name = "agentos", about = "Durable, isolated, mobile-first AI runtime")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply database migrations (needs DATABASE_ADMIN_URL)
    Migrate,
    /// Create/refresh the demo apps and write their keys to .data/demo-apps.json
    Seed {
        #[arg(long)]
        reset: bool,
    },
    /// Run the HTTP API
    Serve,
    /// Run the durable worker (separate process on purpose: kill it and watch runs resume)
    Worker,
    /// Check the local sandbox wiring (--live also calls both model providers once)
    Doctor {
        /// Make one tiny real call to each configured provider and report latency/errors
        #[arg(long)]
        live: bool,
    },
    /// Run a scripted demo against a running API
    Demo {
        #[arg(long, default_value = "http://localhost:8080")]
        api: String,
    },
    /// Workbench: create/inspect apps, edit config, rotate keys (control API client)
    Apps {
        #[command(subcommand)]
        cmd: agentos::workbench::AppsCmd,
        #[arg(long, env = "AGENTOS_API", default_value = "http://localhost:8080")]
        api: String,
        #[arg(long, env = "ADMIN_KEY", default_value = "")]
        admin_key: String,
    },
    /// Workbench: run list, live journal tail, and journal replay
    Runs {
        #[command(flatten)]
        args: agentos::workbench::RunsArgs,
        #[command(subcommand)]
        cmd: Option<agentos::workbench::RunsCmd>,
        #[arg(long, env = "AGENTOS_API", default_value = "http://localhost:8080")]
        api: String,
    },
    /// Workbench: app-wide audit ledger, with chain verification
    Ledger {
        #[command(flatten)]
        args: agentos::workbench::LedgerArgs,
        #[arg(long, env = "AGENTOS_API", default_value = "http://localhost:8080")]
        api: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "agentos=info,sqlx=warn,tower_http=warn".into()),
        )
        .init();

    let cli = Cli::parse();
    let cfg = agentos::config::Config::from_env();

    match cli.command {
        Command::Migrate => {
            let url =
                std::env::var("DATABASE_ADMIN_URL").unwrap_or_else(|_| cfg.database_url.clone());
            let pool = agentos::db::connect(&url).await?;
            agentos::db::migrate(&pool).await?;
            println!("migrations applied");
        }
        Command::Seed { reset } => {
            let url =
                std::env::var("DATABASE_ADMIN_URL").unwrap_or_else(|_| cfg.database_url.clone());
            let pool = agentos::db::connect(&url).await?;
            agentos::db::migrate(&pool).await?;
            let apps = agentos::seed::seed(&pool, reset).await?;
            std::fs::create_dir_all(&cfg.data_dir)?;
            let payload = json!({
                "api_url": cfg.public_base_url,
                "apps": apps.iter().map(|a| json!({
                    "id": a.id,
                    "name": a.name,
                    "slug": a.slug,
                    "app_key": a.publishable_key,
                    "secret_key": a.secret_key,
                })).collect::<Vec<_>>()
            });
            std::fs::write(
                format!("{}/demo-apps.json", cfg.data_dir),
                serde_json::to_string_pretty(&payload)?,
            )?;
            println!("{}", serde_json::to_string_pretty(&payload)?);
        }
        Command::Serve => {
            let state = agentos::api::bootstrap(cfg.clone()).await?;
            tokio::spawn(agentos::api::schedules::ticker(state.clone()));
            let app = agentos::api::router(state);
            let listener = tokio::net::TcpListener::bind(&cfg.bind_addr).await?;
            println!(
                "\n  AgentOS API  http://localhost:{}\n  health       /v1/health\n",
                cfg.bind_addr.rsplit(':').next().unwrap_or("8080")
            );
            axum::serve(listener, app).await?;
        }
        Command::Worker => {
            let state = agentos::api::bootstrap(cfg.clone()).await?;
            tokio::spawn(agentos::api::schedules::ticker(state.clone()));
            agentos::engine::worker::spawn(state).await;
            tokio::signal::ctrl_c().await.ok();
        }
        Command::Doctor { live } => doctor(&cfg, live).await?,
        Command::Demo { api } => demo(&cfg, &api).await?,
        Command::Apps {
            cmd,
            api,
            admin_key,
        } => agentos::workbench::apps(cmd, &api, &admin_key).await?,
        Command::Runs { args, cmd, api } => agentos::workbench::runs(args, cmd, &api).await?,
        Command::Ledger { args, api } => agentos::workbench::ledger(args, &api).await?,
    }
    Ok(())
}

async fn doctor(cfg: &agentos::config::Config, live: bool) -> anyhow::Result<()> {
    println!("AgentOS doctor\n");
    let url = std::env::var("DATABASE_ADMIN_URL").unwrap_or_else(|_| cfg.database_url.clone());
    match agentos::db::connect(&url).await {
        Ok(pool) => {
            let tables: i64 = sqlx::query_scalar(
                "select count(*) from information_schema.tables where table_schema='public'",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            println!("  database      ok ({tables} tables)");
            let rls: i64 = sqlx::query_scalar(
                "select count(*) from pg_tables where schemaname='public' and rowsecurity = true",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            println!("  rls tables    {rls}");
            let role: bool = sqlx::query_scalar(
                "select exists(select 1 from pg_roles where rolname='agentos_app')",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(false);
            println!(
                "  app role      {}",
                if role {
                    "agentos_app"
                } else {
                    "MISSING (run migrate)"
                }
            );
        }
        Err(err) => println!("  database      FAILED: {err}"),
    }
    let blobs = agentos::blobs::build(cfg).await;
    println!("  blobs         {} ({})", blobs.backend(), cfg.s3.bucket);
    println!(
        "  llm           {}{}",
        cfg.llm.provider,
        if cfg.llm_is_live() {
            " (live)"
        } else {
            " (mock — add OPENROUTER_API_KEY)"
        }
    );
    println!(
        "  media         {}{}",
        cfg.media.provider,
        if cfg.media_is_live() {
            " (live)"
        } else {
            " (mock — add FAL_KEY)"
        }
    );
    println!(
        "  signals       {}",
        cfg.signal_webhook
            .as_deref()
            .unwrap_or("no destination (outbox only)")
    );
    println!(
        "  push          {}",
        if cfg.push.provider == "expo" {
            format!("expo → {}", cfg.push.expo_url)
        } else {
            "log only (inbox)".to_string()
        }
    );
    if live {
        probe_providers(cfg).await;
    }
    Ok(())
}

/// One real call per provider, through the same adapters the runtime uses.
/// This is the difference between "the code compiles" and "the key works".
async fn probe_providers(cfg: &agentos::config::Config) {
    use agentos::providers::llm::{Llm, LlmRequest, Msg};
    use agentos::providers::media::{Media, MediaRequest};
    use std::sync::Arc;
    use std::time::Instant;

    println!("\n  live probe (this spends a fraction of a cent)");

    if !cfg.llm_is_live() {
        println!("  llm           skipped: no OPENROUTER_API_KEY / LLM_PROVIDER != openrouter");
    } else {
        let provider = agentos::providers::llm::OpenRouter::new(cfg.clone());
        let req = LlmRequest {
            model: cfg.llm.default_model.clone(),
            messages: vec![Msg::user("Reply with exactly: ok")],
            temperature: 0.0,
            max_tokens: 8,
            json_mode: false,
            task: "probe".into(),
        };
        let started = Instant::now();
        match provider.complete(req, Arc::new(|_| {})).await {
            Ok(out) => println!(
                "  llm           ok  model={} {}ms tokens={}/{} cost={}µ$ text={:?}",
                out.model,
                started.elapsed().as_millis(),
                out.tokens_in,
                out.tokens_out,
                out.cost_micros,
                out.text.trim()
            ),
            Err(err) => println!("  llm           FAILED: {err}"),
        }
    }

    if !cfg.media_is_live() {
        println!("  media         skipped: no FAL_KEY / MEDIA_PROVIDER != fal");
        return;
    }
    let provider = agentos::providers::media::Fal::new(cfg.clone());
    let req = MediaRequest {
        prompt: "a single red apple on a plain white background".into(),
        negative_prompt: None,
        count: 1,
        width: 512,
        height: 512,
        seed: 42,
        variant: 0,
    };
    let started = Instant::now();
    let progress: agentos::providers::media::ProgressSink = Arc::new(|pct, note| {
        if pct % 25 == 0 {
            eprintln!("    media {pct}% {note}");
        }
    });
    match provider.generate(req, progress).await {
        Ok(images) => {
            let first = images.first();
            println!(
                "  media         ok  model={} {}ms images={} first={} bytes",
                first.map(|i| i.model.as_str()).unwrap_or("-"),
                started.elapsed().as_millis(),
                images.len(),
                first.map(|i| i.bytes.len()).unwrap_or(0)
            );
        }
        Err(err) => println!("  media         FAILED: {err}"),
    }
}

async fn demo(cfg: &agentos::config::Config, api: &str) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let health: serde_json::Value = client
        .get(format!("{api}/v1/health"))
        .send()
        .await?
        .json()
        .await?;
    println!("health: {health}");
    let apps_file = format!("{}/demo-apps.json", cfg.data_dir);
    let apps: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&apps_file)?)?;
    let app_key = apps["apps"][0]["app_key"].as_str().unwrap_or_default();

    let session: serde_json::Value = client
        .post(format!("{api}/v1/session"))
        .json(&json!({ "app_key": app_key, "external_user_id": "demo-user-1" }))
        .send()
        .await?
        .json()
        .await?;
    let token = session["token"].as_str().unwrap_or_default().to_string();
    println!("session: user={}", session["user"]["id"]);

    let run: serde_json::Value = client
        .post(format!("{api}/v1/runs"))
        .bearer_auth(&token)
        .json(&json!({ "workflow": "chat", "input": { "message": "What can you do for my app?" } }))
        .send()
        .await?
        .json()
        .await?;
    println!("run: {run}");

    let run_id = run["run_id"].as_str().unwrap_or_default().to_string();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let detail: serde_json::Value = client
            .get(format!("{api}/v1/runs/{run_id}"))
            .bearer_auth(&token)
            .send()
            .await?
            .json()
            .await?;
        let status = detail["run"]["status"].as_str().unwrap_or("").to_string();
        if status == "completed" || status == "failed" {
            println!("status: {status}");
            println!("answer: {}", detail["run"]["output"]["text"]);
            println!("steps: {}", serde_json::to_string_pretty(&detail["steps"])?);
            break;
        }
    }

    let ledger: serde_json::Value = client
        .get(format!("{api}/v1/ledger?verify=1"))
        .bearer_auth(&token)
        .send()
        .await?
        .json()
        .await?;
    println!(
        "ledger: {}",
        serde_json::to_string_pretty(&ledger["verification"])?
    );
    Ok(())
}

#[allow(dead_code)]
fn arc(_: Arc<()>) {}
