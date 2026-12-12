use std::path::PathBuf;

use clap::Parser;
use serde::Serialize;

use anyhow::Context;
use codex_free::config::{
    Cli, CliCommand, ProjectsCommand, ProjectsListArgs, config_path_for_quickstart, load_config,
    load_project_catalog_for_cli,
};
use codex_free::logging;
use codex_free::project_catalog::{
    MAX_PROJECT_LIMIT, ProjectCatalogDiagnostic, ProjectListOutput, ProjectSource,
    ProjectTrustLevel,
};
use codex_free::quickstart;
use codex_free::server::start_http_server;

#[derive(Serialize)]
struct CliProjectListOutput {
    #[serde(flatten)]
    list: ProjectListOutput,
    diagnostics: Vec<ProjectCatalogDiagnostic>,
}

fn source_name(source: ProjectSource) -> &'static str {
    match source {
        ProjectSource::CodexConfig => "codex_config",
        ProjectSource::ExplicitMetadata => "explicit_metadata",
    }
}

fn trust_name(trust: Option<ProjectTrustLevel>) -> &'static str {
    match trust {
        Some(ProjectTrustLevel::Trusted) => "trusted",
        Some(ProjectTrustLevel::Untrusted) => "untrusted",
        None => "explicit",
    }
}

fn run_projects_list(cli: &Cli, args: &ProjectsListArgs) -> Result<(), String> {
    if !(1..=MAX_PROJECT_LIMIT).contains(&args.limit) {
        return Err(format!("--limit must be between 1 and {MAX_PROJECT_LIMIT}"));
    }

    let catalog = load_project_catalog_for_cli(cli)?;
    let output = catalog.list(args.query.as_deref(), args.limit);
    if args.json {
        let output = CliProjectListOutput {
            list: output,
            diagnostics: if args.show_skipped {
                catalog.diagnostics
            } else {
                Vec::new()
            },
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&output)
                .map_err(|error| format!("failed to serialize project catalogue: {error}"))?
        );
        return Ok(());
    }

    println!("Access root: {}", output.access_root);
    println!(
        "Projects: showing {} of {} matches",
        output.projects.len(),
        output.total
    );
    if output.projects.is_empty() {
        println!("  No selectable projects matched.");
    }
    for project in &output.projects {
        println!("- {}", project.name);
        println!("  selector: {}", project.selector);
        println!("  trust: {}", trust_name(project.trust_level));
        println!(
            "  sources: {}",
            project
                .sources
                .iter()
                .copied()
                .map(source_name)
                .collect::<Vec<_>>()
                .join(", ")
        );
        if !project.aliases.is_empty() {
            println!("  aliases: {}", project.aliases.join(", "));
        }
        if let Some(description) = &project.description {
            println!("  description: {description}");
        }
    }
    if !output.warnings.is_empty() {
        println!("Warnings:");
        for warning in &output.warnings {
            println!("- {warning}");
        }
    }
    if args.show_skipped && !catalog.diagnostics.is_empty() {
        println!("Detailed diagnostics:");
        for diagnostic in &catalog.diagnostics {
            println!("- {}", diagnostic.render_local());
        }
    }
    Ok(())
}

fn main() {
    // Parse and handle short-lived CLI commands without creating a worker
    // pool. Only a real server needs the multithreaded async runtime.
    let cli = Cli::parse();
    // We build reqwest with `rustls-no-provider`, so a rustls crypto provider
    // must be installed process-wide before any HTTP client is built. Every
    // client factory installs it too, but do it once up front so any client
    // constructed by a dependency also finds a provider.
    codex_free::tls::ensure_crypto_provider();

    if let Some(CliCommand::Projects {
        command: ProjectsCommand::List(args),
    }) = &cli.command
    {
        if let Err(error) = run_projects_list(&cli, args) {
            eprintln!("Error: {error}");
            std::process::exit(1);
        }
        return;
    }

    logging::init(cli.verbose);

    if let Err(error) = run(cli) {
        eprintln!("Error: {error:#}");
        let status = if error.to_string() == codex_free::context_transcripts::WEB_CAPTURE_RETIRED_ERROR {
            codex_free::context_transcripts::WEB_CAPTURE_RETIRED_EXIT
        } else {
            1
        };
        std::process::exit(status);
    }
}

fn run(mut cli: Cli) -> anyhow::Result<()> {
    if let Some(command) = cli.command.take() {
        match command {
            CliCommand::ContextHistory(args) => {
                if cli.work_dir.is_none(){anyhow::bail!("context-history requires an explicit --work-dir");}
                let cfg=codex_free::config::load_context_history_config(&cli).map_err(anyhow::Error::msg)?;
                return codex_free::context_transcripts::run(&cfg,args).map_err(anyhow::Error::msg);
            }
            CliCommand::CompilerCache(args) => {
                let root=cli.work_dir.as_deref().ok_or_else(||anyhow::anyhow!("compiler-cache requires --work-dir"))?;
                return codex_free::compiler_cache::run(std::path::Path::new(root),args);
            }
            CliCommand::Quickstart => {
                let config = config_path_for_quickstart(&cli).map_err(anyhow::Error::msg)?;
                let args = quickstart::QuickstartArgs {
                    config: config.path,
                    config_explicit: config.explicit,
                    work_dir: cli.work_dir.clone().map(PathBuf::from),
                    port: cli.port,
                };
                let outcome = quickstart::run(args)?;
                if !outcome.start_server {
                    return Ok(());
                }
                cli.work_dir = Some(outcome.work_dir.to_string_lossy().into_owned());
            }
            CliCommand::Projects { .. } => {
                // Project catalogue subcommands are dispatched in `main` before
                // the server path is reached; there is nothing to start here.
                return Ok(());
            }
        }
    }

    let check_config = cli.check_config;
    let require_authentication = cli.require_authentication;
    let config = load_config(cli).map_err(anyhow::Error::msg)?;
    let bearer_configured = config.api_key.as_ref().is_some_and(|key| !key.trim().is_empty());
    if require_authentication && config.openai_tunnel.is_none() && !bearer_configured {
        anyhow::bail!("Authentication required: configure a native tunnel or nonempty bearer token.");
    }
    if check_config {
        let env = codex_free::environment::describe_environment(&config);
        println!("{}", serde_json::json!({
            "valid": true,
            "version": env!("CARGO_PKG_VERSION"),
            "platform": env.platform,
            "arch": env.arch,
            "nativeTools": env.native_tool_count,
            "port": config.port,
            "listenLoopback": config.listen_loopback || config.openai_tunnel.is_some(),
            "tunnelConfigured": config.openai_tunnel.is_some(),
            "bearerConfigured": bearer_configured,
            "executionMode": env.exec.mode,
            "allowedCommands": config.allowed_commands.len(),
            "readOnlyRootCount": config.read_only_root_count(),
            "profile": config.performance.workload_profile,
            "scanSlots": config.scan_scheduler.slots(),
            "batchJobs": config.performance.batch_jobs,
            "readJobs": config.performance.read_jobs,
            "literalIndexFiles": config.performance.literal_index_files,
            "repositoryIndexMib": config.performance.repository_index_mib,
            "repositoryIndexMmapMib": config.performance.repository_index_mmap_mib,
            "adaptiveWorkers": config.performance.adaptive_workers,
            "deferCatalogStartup": config.performance.defer_catalog_startup,
            "maxToolOutputTokens": config.output.max_tool_output_tokens,
            "transcriptAccess": config.memory.transcripts_enabled == Some(true),
            "automaticSemanticRecall": config.memory.automatic_semantic_recall == Some(true),
            "persistentMemoryEnabled": codex_free::memory::memory_enabled(&config),
        }));
        return Ok(());
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()
        .context("create Codex Free runtime")?
        .block_on(start_http_server(config))
        .context("start Codex Free server")
}
