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
    pub app: String,
    #[arg(long, env = "AGENTOS_SECRET_KEY")]
    pub secret_key: String,
    #[arg(long)]
    pub status: Option<String>,
    #[arg(long, default_value_t = 30)]
    pub limit: i64,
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

pub async fn runs(args: RunsArgs, api: &str) -> anyhow::Result<()> {
    let base = api_base(api);
    let mut url = format!(
        "{base}/v1/admin/apps/{}/runs?limit={}",
        args.app, args.limit
    );
    if let Some(status) = args.status {
        url.push_str(&format!("&status={status}"));
    }
    let out = call("GET", &url, ("x-secret-key", &args.secret_key), None).await?;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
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
