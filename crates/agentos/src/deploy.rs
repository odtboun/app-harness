//! One command from the laptop to a running deployment.
//!
//! Everything needed already existed — a multi-stage image, a compose file with Caddy,
//! and `bootstrap.sh` that installs Docker and waits for a certificate. What was
//! missing was the distance between "I have a repo" and "I have a URL": four manual
//! steps, in the right order, none of which told you when it was wrong.
//!
//! `leftspin deploy --host root@1.2.3.4 --domain api.example.com` does:
//!
//!   1. `ssh` preflight — reachable, and Docker present (installable by bootstrap);
//!   2. `rsync` the tree, excluding build output, dependencies and local data;
//!   3. run `bootstrap.sh` on the host with stdio inherited, so a 15-minute first build
//!      shows its progress instead of looking hung;
//!   4. read the admin key back out of `/data/secrets.env` and print the two exports
//!      that make the CLI usable immediately.
//!
//! Secrets are generated on the host and never travel: the rsync excludes `.env` and
//! `.data`. Provider keys, if you want them, go in `.env.deploy` in the repo root
//! (gitignored) — bootstrap copies it to `.env` on first boot.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context};

#[derive(Debug, Clone)]
pub struct DeployArgs {
    pub host: String,
    pub domain: String,
    pub email: Option<String>,
    /// Where the tree lands on the host.
    pub remote_path: String,
    pub dry_run: bool,
}

impl Default for DeployArgs {
    fn default() -> Self {
        Self {
            host: String::new(),
            domain: String::new(),
            email: None,
            remote_path: "/opt/leftspin".into(),
            dry_run: false,
        }
    }
}

/// The three steps, as argument vectors, so they can be asserted without a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub prepare: Vec<String>,
    pub sync: Vec<String>,
    pub bootstrap: Vec<String>,
    pub admin_key: Vec<String>,
}

pub fn plan(args: &DeployArgs, repo: &Path) -> Plan {
    let target = format!("{}:{}", args.host, args.remote_path);
    let email = args
        .email
        .as_ref()
        .map(|e| format!(" --email {e}"))
        .unwrap_or_default();

    Plan {
        prepare: vec![
            "ssh".into(),
            args.host.clone(),
            format!("mkdir -p {}", args.remote_path),
        ],
        sync: vec![
            "rsync".into(),
            "-az".into(),
            "--delete".into(),
            "--exclude".into(),
            "target/".into(),
            "--exclude".into(),
            "node_modules/".into(),
            "--exclude".into(),
            ".git/".into(),
            "--exclude".into(),
            ".data/".into(),
            "--exclude".into(),
            ".env".into(),
            "--exclude".into(),
            "deploy/vps/.env".into(),
            format!("{}/", repo.display()),
            target,
        ],
        bootstrap: vec![
            "ssh".into(),
            args.host.clone(),
            format!(
                "cd {}/deploy/vps && chmod +x bootstrap.sh && ./bootstrap.sh {}{}",
                args.remote_path, args.domain, email
            ),
        ],
        admin_key: vec![
            "ssh".into(),
            args.host.clone(),
            format!(
                "cd {}/deploy/vps && docker compose -f compose.prod.yaml exec -T leftspin \
                 sh -c '. /data/secrets.env; echo \"$ADMIN_KEY\"'",
                args.remote_path
            ),
        ],
    }
}

fn run_step(argv: &[String], capture: bool) -> anyhow::Result<Option<String>> {
    let (program, rest) = argv.split_first().context("empty command")?;
    let mut cmd = Command::new(program);
    cmd.args(rest);
    if capture {
        let out = cmd.output().with_context(|| format!("running {program}"))?;
        if !out.status.success() {
            bail!(
                "{} failed ({}): {}",
                program,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        return Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        ));
    }
    let status = cmd.status().with_context(|| format!("running {program}"))?;
    if !status.success() {
        bail!("{program} exited with {status}");
    }
    Ok(None)
}

pub async fn deploy(args: DeployArgs) -> anyhow::Result<()> {
    if args.host.trim().is_empty() || args.domain.trim().is_empty() {
        bail!("both --host and --domain are required (e.g. --host root@1.2.3.4 --domain api.example.com)");
    }
    let repo = std::env::current_dir().context("current directory")?;
    let repo: PathBuf = repo;
    let steps = plan(&args, &repo);

    if args.dry_run {
        println!("# dry run: these are the commands, in order");
        for argv in [&steps.prepare, &steps.sync, &steps.bootstrap] {
            println!("{}", argv.join(" "));
        }
        println!("# then: {}", steps.admin_key.join(" "));
        return Ok(());
    }

    for tool in ["ssh", "rsync"] {
        if Command::new(tool).arg("-version").output().is_err() {
            bail!("{tool} is not installed on this machine");
        }
    }

    println!("▸ preflight: {} reachable", args.host);
    run_step(&steps.prepare, false)?;

    println!("▸ syncing the tree to {}", args.remote_path);
    run_step(&steps.sync, false)?;

    println!(
        "▸ bootstrapping https://{} (first build compiles Rust: 10-15 min)",
        args.domain
    );
    run_step(&steps.bootstrap, false)?;

    println!("▸ reading the control-plane key");
    let key = run_step(&steps.admin_key, true)?.unwrap_or_default();
    if key.is_empty() {
        bail!(
            "{} is empty — check `docker compose exec leftspin sh -c '. /data/secrets.env; echo $ADMIN_KEY'` on the host",
            "/data/secrets.env"
        );
    }

    println!("\n  export LEFTSPIN_API=https://{}", args.domain);
    println!("  export ADMIN_KEY={key}");
    println!(
        "\n  leftspin init --api https://{} --admin-key \"$ADMIN_KEY\" --name \"MyApp\" --slug myapp",
        args.domain
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> DeployArgs {
        DeployArgs {
            host: "root@203.0.113.9".into(),
            domain: "api.example.com".into(),
            email: Some("ops@example.com".into()),
            ..Default::default()
        }
    }

    #[test]
    fn the_plan_carries_the_domain_email_and_never_ships_a_secret() {
        let repo = PathBuf::from("/tmp/repo");
        let plan = plan(&args(), &repo);

        assert_eq!(plan.prepare[0], "ssh");
        assert!(plan.bootstrap[2].contains("./bootstrap.sh api.example.com"));
        assert!(plan.bootstrap[2].contains("--email ops@example.com"));
        assert!(plan.admin_key[2].contains("/data/secrets.env"));

        let sync = plan.sync.join(" ");
        for excluded in ["--exclude .env", "--exclude .data/", "--exclude target/"] {
            assert!(sync.contains(excluded), "sync must exclude {excluded}");
        }
        assert!(sync.ends_with("root@203.0.113.9:/opt/leftspin"));
    }

    #[test]
    fn a_missing_email_is_simply_absent() {
        let mut a = args();
        a.email = None;
        let plan = plan(&a, &PathBuf::from("/tmp/repo"));
        assert!(!plan.bootstrap[2].contains("--email"));
    }

    #[tokio::test]
    async fn host_and_domain_are_required_before_anything_runs() {
        let err = deploy(DeployArgs::default()).await.expect_err("refuses");
        assert!(format!("{err}").contains("--host and --domain"));
    }
}
