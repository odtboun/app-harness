use std::sync::Arc;

use clap::{Parser, Subcommand};
use serde_json::json;

#[derive(Parser)]
#[command(
    name = "harness",
    version,
    about = "Leftspin App Harness — durable, isolated AI features for mobile apps",
    long_about = "The App Harness service: durable runs, per-user isolation, quotas, artifacts and metering.\n\
                  This binary is the operator side (`serve`, `worker`, `migrate`, `seed`, `doctor`, `apps`, `runs`).\n\
                  Developer-side commands (`leftspin init`, `leftspin push`, `leftspin runs tail`) ship with the App SDK."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Control API base URL — any deployment, local or hosted.
    /// Global so `leftspin runs tail <id> --api https://…` works too.
    #[arg(
        long,
        env = "HARNESS_API",
        default_value = "http://localhost:8080",
        global = true
    )]
    api: String,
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
    Serve {
        /// Also run the durable worker and scheduler in this process
        /// (the shape a single-container deployment needs)
        #[arg(long)]
        with_worker: bool,
    },
    /// Run the durable worker (separate process on purpose: kill it and watch runs resume)
    Worker,
    /// Check the local sandbox wiring (--live also calls both model providers once)
    Doctor {
        /// Make one tiny real call to each configured provider and report latency/errors
        #[arg(long)]
        live: bool,
    },
    /// Run a scripted demo against a running API
    Demo,
    /// Workbench: create/inspect apps, edit config, rotate keys (control API client)
    Apps {
        #[command(subcommand)]
        cmd: harness::workbench::AppsCmd,
        #[arg(long, env = "ADMIN_KEY", default_value = "")]
        admin_key: String,
    },
    /// Create an app on a deployment, print its keys, optionally write an Xcode xcconfig
    Init(harness::workbench::InitArgs),
    /// Workbench: run list, live journal tail, and journal replay
    Runs {
        #[command(flatten)]
        args: harness::workbench::RunsArgs,
        #[command(subcommand)]
        cmd: Option<harness::workbench::RunsCmd>,
    },
    /// Workbench: app-wide audit ledger, with chain verification
    Ledger {
        #[command(flatten)]
        args: harness::workbench::LedgerArgs,
    },
    /// Ship this tree to a host and bootstrap it: Docker, Caddy, TLS, health check
    Deploy {
        /// e.g. root@203.0.113.9
        #[arg(long)]
        host: String,
        /// the hostname whose DNS A record already points at --host
        #[arg(long)]
        domain: String,
        /// Let's Encrypt contact address
        #[arg(long)]
        email: Option<String>,
        #[arg(long, default_value = "/opt/leftspin")]
        remote_path: String,
        /// Print the commands instead of running them
        #[arg(long)]
        dry_run: bool,
    },
    /// Rotate the deployment's own secrets (JWT, artifact signing, admin key, db password)
    Secrets {
        #[command(subcommand)]
        cmd: SecretsCmd,
    },
}

#[derive(clap::Subcommand)]
enum SecretsCmd {
    /// Rewrite the secrets file atomically; the new values apply on the next start
    Rotate {
        /// Defaults to $SECRETS_FILE, then /data/secrets.env
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        /// Keep the control-plane key (rotating it mid-incident locks you out)
        #[arg(long)]
        keep_admin: bool,
        /// Also rotate the harness_app database password (needs DATABASE_ADMIN_URL)
        #[arg(long)]
        rotate_db: bool,
    },
    /// Rewrap every tenant provider key: HARNESS_MASTER_KEY_PREVIOUS -> HARNESS_MASTER_KEY
    Rewrap {
        /// Version number to stamp on rewrapped rows (must match the new key's generation)
        #[arg(long, default_value_t = 1)]
        version: i32,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "harness=info,sqlx=warn,tower_http=warn".into()),
        )
        .init();

    let cli = Cli::parse();
    let cfg = harness::config::Config::from_env();

    let api = cli.api.clone();
    match cli.command {
        Command::Deploy {
            host,
            domain,
            email,
            remote_path,
            dry_run,
        } => {
            harness::deploy::deploy(harness::deploy::DeployArgs {
                host,
                domain,
                email,
                remote_path,
                dry_run,
            })
            .await?;
        }
        Command::Secrets { cmd } => match cmd {
            SecretsCmd::Rewrap { version } => {
                let old = std::env::var("HARNESS_MASTER_KEY_PREVIOUS").map_err(|_| {
                    anyhow::anyhow!("HARNESS_MASTER_KEY_PREVIOUS is required for rewrap")
                })?;
                let new = std::env::var("HARNESS_MASTER_KEY")
                    .map_err(|_| anyhow::anyhow!("HARNESS_MASTER_KEY is required for rewrap"))?;
                let url = std::env::var("DATABASE_ADMIN_URL")
                    .unwrap_or_else(|_| cfg.database_url.clone());
                let pool = harness::db::connect(&url).await?;
                let (rewrapped, failed) =
                    harness::byok::rewrap_all(&pool, &old, &new, version).await?;
                println!("rewrapped {rewrapped} secret(s) to master key v{version}");
                if !failed.is_empty() {
                    eprintln!("could not rewrap {} secret(s):", failed.len());
                    for line in &failed {
                        eprintln!("  {line}");
                    }
                    std::process::exit(1);
                }
            }
            SecretsCmd::Rotate {
                file,
                keep_admin,
                rotate_db,
            } => {
                let file = file.unwrap_or_else(harness::secrets::default_path);
                let report = harness::secrets::rotate(harness::secrets::RotateOptions {
                    file: file.clone(),
                    keep_admin,
                    rotate_db,
                })
                .await?;
                println!(
                    "rotated {} in {}",
                    report.rotated.join(", "),
                    file.display()
                );
                if !report.kept.is_empty() {
                    println!("kept {}", report.kept.join(", "));
                }
                if let Some(key) = report.admin_key {
                    // printed once, on purpose: it is not recoverable from the file
                    // without a shell on the box
                    println!("new ADMIN_KEY (save it now): {key}");
                }
                if report.restart_required {
                    println!("restart the process to apply: docker restart <container>");
                }
            }
        },
        Command::Migrate => {
            let url =
                std::env::var("DATABASE_ADMIN_URL").unwrap_or_else(|_| cfg.database_url.clone());
            let pool = harness::db::connect(&url).await?;
            harness::db::migrate(&pool, cfg.app_db_password.as_deref()).await?;
            println!("migrations applied");
        }
        Command::Seed { reset } => {
            let url =
                std::env::var("DATABASE_ADMIN_URL").unwrap_or_else(|_| cfg.database_url.clone());
            let pool = harness::db::connect(&url).await?;
            harness::db::migrate(&pool, cfg.app_db_password.as_deref()).await?;
            let apps = harness::seed::seed(&pool, reset).await?;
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
        Command::Serve { with_worker } => {
            guard_production(&cfg)?;
            let state = harness::api::bootstrap(cfg.clone()).await?;
            tokio::spawn(harness::api::schedules::ticker(state.clone()));
            if with_worker {
                // one process, one container: the shape a $1/month deployment needs
                tokio::spawn(harness::engine::worker::spawn(state.clone()));
                println!("  worker        embedded in this process");
            }
            let app = harness::api::router(state);
            let listener = tokio::net::TcpListener::bind(&cfg.bind_addr).await?;
            println!(
                "\n  leftspin API  http://localhost:{}\n  health        /v1/health\n",
                cfg.bind_addr.rsplit(':').next().unwrap_or("8080")
            );

            let (drain_tx, drain_rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = drain_rx.await;
                    })
                    .await
            });
            shutdown_signal().await;
            tracing::info!("draining: no new connections, in-flight requests get 25s");
            harness::engine::worker::stop();
            let _ = drain_tx.send(());
            if tokio::time::timeout(std::time::Duration::from_secs(25), server)
                .await
                .is_err()
            {
                tracing::warn!(
                    "drain cap reached; open streams are closed and clients resume from `after`"
                );
            }
        }
        Command::Worker => {
            guard_production(&cfg)?;
            let state = harness::api::bootstrap(cfg.clone()).await?;
            tokio::spawn(harness::api::schedules::ticker(state.clone()));
            tokio::spawn(harness::engine::worker::spawn(state));
            shutdown_signal().await;
            harness::engine::worker::stop();
            // give in-flight runs a moment; anything unfinished is recovered by the lease
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        Command::Doctor { live } => doctor(&cfg, live).await?,
        Command::Demo => demo(&cfg, &api).await?,
        Command::Apps { cmd, admin_key } => harness::workbench::apps(cmd, &api, &admin_key).await?,
        Command::Init(args) => harness::workbench::init(&api, args).await?,
        Command::Runs { args, cmd } => harness::workbench::runs(args, cmd, &api).await?,
        Command::Ledger { args } => harness::workbench::ledger(args, &api).await?,
    }
    Ok(())
}

/// Refuse to serve a public deployment with development defaults. A deployed box
/// with the sandbox JWT secret is a forgeable-identity bug, so this is a boot-time
/// check rather than a warning in a log nobody reads.
fn guard_production(cfg: &harness::config::Config) -> anyhow::Result<()> {
    if cfg.env_name != "production" {
        return Ok(());
    }
    let dev_defaults = [
        "dev-only-jwt-secret-change-me",
        "agnt_admin_dev_key",
        "dev-only-artifact-secret",
    ];
    for (name, value) in [
        ("JWT_SECRET", &cfg.jwt_secret),
        ("ADMIN_KEY", &cfg.admin_key),
        ("ARTIFACT_SIGNING_SECRET", &cfg.artifact_signing_secret),
    ] {
        if value.len() < 32 || dev_defaults.contains(&value.as_str()) {
            anyhow::bail!(
                "{name} must be a random value of at least 32 characters when APP_ENV=production"
            );
        }
    }
    if !cfg.public_base_url.starts_with("https://") {
        anyhow::bail!(
            "PUBLIC_BASE_URL must be https:// in production: it mints stream and artifact URLs"
        );
    }
    if cfg.app_db_password.is_none() {
        anyhow::bail!("APP_DB_PASSWORD must be set in production: the app role is created with a known development password");
    }
    Ok(())
}

/// SIGINT or SIGTERM, whichever arrives first.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

async fn doctor(cfg: &harness::config::Config, live: bool) -> anyhow::Result<()> {
    println!("App Harness doctor\n");
    // A diagnostic that always exits 0 is a diagnostic nobody can put in a deploy script.
    // Each line below either reports a fact or counts a problem; the exit code is the sum.
    let mut problems = 0u32;
    let url = std::env::var("DATABASE_ADMIN_URL").unwrap_or_else(|_| cfg.database_url.clone());
    match harness::db::connect(&url).await {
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
                "select exists(select 1 from pg_roles where rolname='harness_app')",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(false);
            let role_safe: bool = sqlx::query_scalar(
                "select coalesce(bool_and(not rolsuper and not rolbypassrls), false)
                   from pg_roles where rolname='harness_app'",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(false);
            println!(
                "  app role      {}",
                if role && role_safe {
                    "harness_app (non-superuser, no RLS bypass)"
                } else if role {
                    problems += 1;
                    "harness_app CAN BYPASS RLS — the isolation wall is off"
                } else {
                    problems += 1;
                    "MISSING (run migrate)"
                }
            );
            let forced: i64 = sqlx::query_scalar(
                "select count(*) from pg_class
                  where relnamespace = 'public'::regnamespace
                    and relkind = 'r' and relrowsecurity and relforcerowsecurity",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            let protected: i64 = sqlx::query_scalar(
                "select count(*) from pg_class
                  where relnamespace = 'public'::regnamespace
                    and relkind = 'r' and relrowsecurity",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            println!(
                "  rls           {forced}/{protected} scoped tables FORCEd{}",
                if forced == protected && protected > 0 {
                    ""
                } else {
                    problems += 1;
                    " — some tables only ENABLE it"
                }
            );
            // Migrations have no applied-table: three markers from the newest files are the
            // cheapest honest proof that every file replayed successfully.
            // `::bigint` matters: the CASE sum is int4, and decoding int4 into i64 fails
            // silently through `unwrap_or(0)` — which is how this check first reported
            // every migration as missing.
            let markers: i64 = sqlx::query_scalar(
                "select ((case when exists(select 1 from information_schema.columns
                     where table_name='app_secrets' and column_name='key_version') then 1 else 0 end)
                      + (case when exists(select 1 from information_schema.tables
                     where table_name='app_contexts') then 1 else 0 end)
                      + (case when exists(select 1 from information_schema.columns
                     where table_name='runs' and column_name='context_version') then 1 else 0 end))::bigint",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            println!(
                "  migrations    {}",
                if markers == 3 {
                    "applied (0001-0008)"
                } else {
                    problems += 1;
                    "INCOMPLETE — run `harness migrate`"
                }
            );
            // A secret wrapped with a master key this deployment cannot read is a failure,
            // not a warning: the first request from that tenant would 500.
            let unreadable: i64 = sqlx::query_scalar(
                "select count(*) from app_secrets where not legacy and key_version <> $1",
            )
            .bind(cfg.master_key_version)
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            let stored: i64 =
                sqlx::query_scalar("select count(*) from app_secrets where not legacy")
                    .fetch_one(&pool)
                    .await
                    .unwrap_or(0);
            if cfg.master_key.trim().is_empty() {
                if stored > 0 {
                    problems += 1;
                    println!(
                        "  master key    NOT SET but {stored} secret(s) are stored — they cannot be read"
                    );
                } else {
                    println!("  master key    not set (BYOK unavailable; no tenant keys stored)");
                }
            } else {
                match harness::crypto::parse_master_key(&cfg.master_key) {
                    Ok(_) if unreadable == 0 => println!(
                        "  master key    v{} (ok, every secret readable)",
                        cfg.master_key_version
                    ),
                    Ok(_) => {
                        problems += 1;
                        println!(
                            "  master key    v{} — {unreadable} secret(s) wrapped with another version: `harness secrets rewrap --version {}`",
                            cfg.master_key_version, cfg.master_key_version
                        );
                    }
                    Err(err) => {
                        problems += 1;
                        println!("  master key    INVALID: {err}");
                    }
                }
            }
        }
        Err(err) => {
            println!("  database      FAILED: {err}");
            problems += 1;
        }
    }
    let blobs = harness::blobs::build(cfg).await;
    // A bucket that lists but cannot store is a deployment that fails at the first upload:
    // write then read a throwaway object, which is the only honest check.
    let probe_key = format!("_doctor/{}", uuid::Uuid::new_v4());
    let reachable =
        blobs.put(&probe_key, b"ok".to_vec()).await.is_ok() && blobs.get(&probe_key).await.is_ok();
    if !reachable {
        problems += 1;
    }
    println!(
        "  blobs         {} ({}){}",
        blobs.backend(),
        cfg.s3.bucket,
        if reachable {
            " — writable"
        } else {
            " — UNREACHABLE (check bucket/credentials)"
        }
    );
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
    // The model ids are configuration, not code: printing them is the difference between
    // "video somehow does not work" and "FAL_VIDEO_UNDERSTANDING_MODEL is empty".
    let or_unset = |model: &str| {
        if model.trim().is_empty() {
            "(unset)".to_string()
        } else {
            model.to_string()
        }
    };
    println!(
        "  media models  image={} video={} video_understanding={} stt={} tts={}",
        or_unset(&cfg.media.model),
        or_unset(&cfg.media.video_model),
        or_unset(&cfg.media.video_understanding_model),
        or_unset(&cfg.media.stt_model),
        or_unset(&cfg.media.tts_model),
    );
    // What the runtime would actually call: the provider's own binding table, which is what
    // an override (MEDIA_BINDINGS) changes. This is the line that answers "which model ran,
    // in which transport, at what price" without reading code.
    let media: std::sync::Arc<dyn harness::providers::media::Media> = if cfg.media_is_live() {
        std::sync::Arc::new(harness::providers::media::Fal::new(cfg.clone()))
    } else {
        std::sync::Arc::new(harness::providers::media::MockMedia::new(cfg.clone()))
    };
    let bindings = media.model_bindings();
    println!("  media bindings {}", bindings.len());
    for binding in &bindings {
        // The same availability `GET /v1/models` reports (MODEL_BINDINGS.md §5). A key that
        // is missing is a reason to say so, not a reason to refuse to boot.
        let unavailable = binding
            .unavailable(cfg)
            .map(|reason| format!(" · unavailable: {reason}"))
            .unwrap_or_default();
        println!(
            "    {:<18} {:<34} {} · {}µ$/{}{}{}",
            binding.capability,
            binding.model,
            binding.transport,
            binding.price_micros,
            binding.unit,
            binding
                .auth_env
                .as_deref()
                .map(|env| format!(" · key via {env}"))
                .unwrap_or_default(),
            unavailable,
        );
    }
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
    if problems > 0 {
        eprintln!("\n{problems} problem(s) — this deployment is not ready");
        std::process::exit(1);
    }
    println!("\nno problems found");
    Ok(())
}

/// One real call per provider, through the same adapters the runtime uses.
/// This is the difference between "the code compiles" and "the key works".
async fn probe_providers(cfg: &harness::config::Config) {
    use harness::providers::llm::{Llm, LlmRequest, Msg};
    use harness::providers::media::{ImageRequest, Media, SpeechRequest};
    use std::sync::Arc;
    use std::time::Instant;

    println!("\n  live probe (this spends a fraction of a cent)");

    if !cfg.llm_is_live() {
        println!("  llm           skipped: no OPENROUTER_API_KEY / LLM_PROVIDER != openrouter");
    } else {
        let provider = harness::providers::llm::OpenRouter::new(cfg.clone());
        let req = LlmRequest {
            model: cfg.llm.default_model.clone(),
            messages: vec![Msg::user("Reply with exactly: ok")],
            temperature: 0.0,
            max_tokens: 8,
            json_mode: false,
            task: "probe".into(),
            attachments: Vec::new(),
            ..Default::default()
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
    let provider = harness::providers::media::Fal::new(cfg.clone());
    let caps = provider.capabilities();
    println!(
        "  media caps    image={} video={} video_understanding={} transcribe={} speech={}",
        caps.image, caps.video, caps.video_understanding, caps.transcribe, caps.speech
    );
    let req = ImageRequest {
        prompt: "a single red apple on a plain white background".into(),
        negative_prompt: None,
        count: 1,
        width: 512,
        height: 512,
        seed: 42,
        variant: 0,
        reference: None,
    };
    let started = Instant::now();
    let progress: harness::providers::media::ProgressSink = Arc::new(|pct, note| {
        if pct % 25 == 0 {
            eprintln!("    media {pct}% {note}");
        }
    });
    match provider.generate_image(req, progress).await {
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
    // Each modality is its own configured model id (nothing is invented here): an
    // unconfigured one is reported as such instead of failing at the provider.
    if caps.speech {
        match provider
            .speak(SpeechRequest {
                text: "harness doctor".into(),
                voice: None,
            })
            .await
        {
            Ok(audio) => println!(
                "  media tts     ok  model={} {} bytes",
                audio.model,
                audio.bytes.len()
            ),
            Err(err) => println!("  media tts     FAILED: {err}"),
        }
    } else {
        println!("  media tts     not configured (FAL_TTS_MODEL)");
    }
    if !caps.video {
        println!("  media video   not configured (FAL_VIDEO_MODEL)");
    }
    if !caps.transcribe {
        println!("  media stt     not configured (FAL_STT_MODEL)");
    }
}

async fn demo(cfg: &harness::config::Config, api: &str) -> anyhow::Result<()> {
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
