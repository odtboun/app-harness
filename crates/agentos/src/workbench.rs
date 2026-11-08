//! Workbench CLI — the devtool side of the platform.
//!
//! Everything here talks to the control API, so it exercises the same surface a
//! dashboard would use. No direct database access: the CLI is a client, like the
//! dashboard will be.

use anyhow::{bail, Context};
use clap::Subcommand;
use serde_json::{json, Value};

fn api_base(api: &str) -> String {
    api.trim_end_matches('/').to_string()
}

async fn call(
    method: &str,
    url: &str,
    header: (&str, &str),
    body: Option<Value>,
) -> anyhow::Result<Value> {
    let client = reqwest::Client::new();
    let mut req = client
        .request(method.parse()?, url)
        .header(header.0, header.1);
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req.send().await.context("request failed")?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    if !status.is_success() {
        let message = value
            .pointer("/error/message")
            .and_then(|v| v.as_str())
            .unwrap_or("request failed");
        bail!("{status}: {message}");
    }
    Ok(value)
}

#[derive(Subcommand)]
pub enum AppsCmd {
    /// List every app with users, runs, spend and protected users (bootstrap key)
    List,
    /// Create an app and print its keys once
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        slug: String,
        /// JSON object merged into the app config
        #[arg(long, default_value = "{}")]
        config: String,
    },
    /// Show an app's config
    Show {
        #[arg(long, env = "AGENTOS_APP")]
        app: String,
        #[arg(long, env = "AGENTOS_SECRET_KEY")]
        secret_key: String,
    },
    /// Merge a JSON object into an app's config (prompts, limits, routing, plan)
    Config {
        #[arg(long, env = "AGENTOS_APP")]
        app: String,
        #[arg(long, env = "AGENTOS_SECRET_KEY")]
        secret_key: String,
        #[arg(long)]
        json: String,
    },
    /// Rotate both keys; every live session token is revoked
    Rotate {
        #[arg(long, env = "AGENTOS_APP")]
        app: String,
        #[arg(long, env = "AGENTOS_SECRET_KEY")]
        secret_key: String,
    },
    /// Runs, spend, protected users, outbox status
    Overview {
        #[arg(long, env = "AGENTOS_APP")]
        app: String,
        #[arg(long, env = "AGENTOS_SECRET_KEY")]
        secret_key: String,
    },
    /// Conversion events and their delivery status
    Signals {
        #[arg(long, env = "AGENTOS_APP")]
        app: String,
        #[arg(long, env = "AGENTOS_SECRET_KEY")]
        secret_key: String,
    },
}

#[derive(clap::Args)]
pub struct RunsArgs {
    #[arg(long, env = "AGENTOS_APP")]
    pub app: Option<String>,
    #[arg(long, env = "AGENTOS_SECRET_KEY")]
    pub secret_key: Option<String>,
    #[arg(long)]
    pub status: Option<String>,
    #[arg(long, default_value_t = 30)]
    pub limit: i64,
}

#[derive(Subcommand)]
pub enum RunsCmd {
    /// Follow one run's journal in a terminal (polls the control API)
    Tail {
        run_id: String,
        #[arg(long, env = "AGENTOS_APP")]
        app: Option<String>,
        #[arg(long, env = "AGENTOS_SECRET_KEY")]
        secret_key: Option<String>,
        #[arg(long, default_value_t = 0)]
        after: i32,
    },
    /// Re-execute a run: journal-replay by default, `--fresh` to run the workflow again
    Replay {
        run_id: String,
        #[arg(long, env = "AGENTOS_APP")]
        app: Option<String>,
        #[arg(long, env = "AGENTOS_SECRET_KEY")]
        secret_key: Option<String>,
        /// ignore the journal and re-run every step
        #[arg(long)]
        fresh: bool,
        /// don't follow the new run after creating it
        #[arg(long)]
        no_tail: bool,
    },
}

#[derive(clap::Args)]
pub struct LedgerArgs {
    #[arg(long, env = "AGENTOS_APP")]
    pub app: String,
    #[arg(long, env = "AGENTOS_SECRET_KEY")]
    pub secret_key: String,
    #[arg(long, default_value_t = 50)]
    pub limit: i64,
    /// Recompute the hash chain
    #[arg(long)]
    pub verify: bool,
}

pub async fn apps(cmd: AppsCmd, api: &str, admin_key: &str) -> anyhow::Result<()> {
    let base = api_base(api);
    let out = match cmd {
        AppsCmd::List => {
            if admin_key.is_empty() {
                bail!("apps list needs the bootstrap key (--admin-key or ADMIN_KEY)");
            }
            call(
                "GET",
                &format!("{base}/v1/admin/apps"),
                ("x-admin-key", admin_key),
                None,
            )
            .await?
        }
        AppsCmd::Create { name, slug, config } => {
            if admin_key.is_empty() {
                bail!("apps create needs the bootstrap key (--admin-key or ADMIN_KEY)");
            }
            let config: Value = serde_json::from_str(&config).context("--config must be JSON")?;
            call(
                "POST",
                &format!("{base}/v1/admin/apps"),
                ("x-admin-key", admin_key),
                Some(json!({ "name": name, "slug": slug, "config": config })),
            )
            .await?
        }
        AppsCmd::Show { app, secret_key } => {
            call(
                "GET",
                &format!("{base}/v1/admin/apps/{app}"),
                ("x-secret-key", &secret_key),
                None,
            )
            .await?
        }
        AppsCmd::Config {
            app,
            secret_key,
            json: patch,
        } => {
            let patch: Value = serde_json::from_str(&patch).context("--json must be JSON")?;
            call(
                "PATCH",
                &format!("{base}/v1/admin/apps/{app}"),
                ("x-secret-key", &secret_key),
                Some(json!({ "config": patch })),
            )
            .await?
        }
        AppsCmd::Rotate { app, secret_key } => {
            call(
                "POST",
                &format!("{base}/v1/admin/apps/{app}/rotate-keys"),
                ("x-secret-key", &secret_key),
                None,
            )
            .await?
        }
        AppsCmd::Overview { app, secret_key } => {
            call(
                "GET",
                &format!("{base}/v1/admin/apps/{app}/overview"),
                ("x-secret-key", &secret_key),
                None,
            )
            .await?
        }
        AppsCmd::Signals { app, secret_key } => {
            call(
                "GET",
                &format!("{base}/v1/admin/apps/{app}/signals"),
                ("x-secret-key", &secret_key),
                None,
            )
            .await?
        }
    };
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

pub async fn runs(args: RunsArgs, cmd: Option<RunsCmd>, api: &str) -> anyhow::Result<()> {
    let base = api_base(api);
    match cmd {
        None => {
            let app = args
                .app
                .ok_or_else(|| anyhow::anyhow!("--app is required (or AGENTOS_APP)"))?;
            let secret = args.secret_key.ok_or_else(|| {
                anyhow::anyhow!("--secret-key is required (or AGENTOS_SECRET_KEY)")
            })?;
            let mut url = format!("{base}/v1/admin/apps/{app}/runs?limit={}", args.limit);
            if let Some(status) = args.status {
                url.push_str(&format!("&status={status}"));
            }
            let out = call("GET", &url, ("x-secret-key", &secret), None).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Some(RunsCmd::Tail {
            run_id,
            app,
            secret_key,
            after,
        }) => {
            let app = app.ok_or_else(|| anyhow::anyhow!("--app is required (or AGENTOS_APP)"))?;
            let secret = secret_key.ok_or_else(|| {
                anyhow::anyhow!("--secret-key is required (or AGENTOS_SECRET_KEY)")
            })?;
            tail(&base, &app, &secret, &run_id, after).await?;
        }
        Some(RunsCmd::Replay {
            run_id,
            app,
            secret_key,
            fresh,
            no_tail,
        }) => {
            let app = app.ok_or_else(|| anyhow::anyhow!("--app is required (or AGENTOS_APP)"))?;
            let secret = secret_key.ok_or_else(|| {
                anyhow::anyhow!("--secret-key is required (or AGENTOS_SECRET_KEY)")
            })?;
            let out = call(
                "POST",
                &format!("{base}/v1/admin/apps/{app}/runs/{run_id}/replay"),
                ("x-secret-key", &secret),
                Some(json!({ "use_journal": !fresh })),
            )
            .await?;
            let new_id = out
                .get("run_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("no run_id in replay response"))?
                .to_string();
            let reused = out
                .get("steps_reused")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            println!(
                "replayed {} -> {} ({} steps reused from the journal)",
                run_id, new_id, reused
            );
            if !no_tail {
                tail(&base, &app, &secret, &new_id, 0).await?;
            }
        }
    }
    Ok(())
}

/// Poll the control API instead of speaking SSE: works anywhere a terminal does.
async fn tail(
    base: &str,
    app: &str,
    secret: &str,
    run_id: &str,
    mut after: i32,
) -> anyhow::Result<()> {
    let mut idle = 0u32;
    loop {
        let url = format!("{base}/v1/admin/apps/{app}/runs/{run_id}/events?after={after}");
        let out = call("GET", &url, ("x-secret-key", secret), None).await?;
        let events = out
            .get("events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for event in &events {
            let seq = event.get("seq").and_then(|v| v.as_i64()).unwrap_or(0);
            let kind = event.get("type").and_then(|v| v.as_str()).unwrap_or("?");
            let data = event.get("data").cloned().unwrap_or(json!({}));
            let data = data.to_string();
            let data = if data.len() > 160 {
                format!("{}…", &data[..157])
            } else {
                data
            };
            println!("{seq:>6}  {kind:<20} {data}");
            after = seq as i32;
        }
        let status = out.get("status").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(status, "completed" | "failed" | "canceled") {
            println!("— {status}");
            return Ok(());
        }
        if events.is_empty() {
            idle += 1;
            if idle > 900 {
                bail!("gave up after 15 minutes with no new events (status: {status})");
            }
        } else {
            idle = 0;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

pub async fn ledger(args: LedgerArgs, api: &str) -> anyhow::Result<()> {
    let base = api_base(api);
    let mut url = format!(
        "{base}/v1/admin/apps/{}/ledger?limit={}",
        args.app, args.limit
    );
    if args.verify {
        url.push_str("&verify=1");
    }
    let out = call("GET", &url, ("x-secret-key", &args.secret_key), None).await?;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}
