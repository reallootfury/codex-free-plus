//! Validate an operator configuration without starting a server.
use clap::Parser;
use codex_free::config::{Cli, load_config};
fn main() {
    let cli = Cli::parse();
    let config = load_config(cli).unwrap_or_else(|e| {
        eprintln!("Configuration validation failed: {e}");
        std::process::exit(1);
    });
    println!(
        "Configuration valid; project: {}",
        config.work_dir.display()
    );
    println!(
        "Scan slots: {}; batch jobs: {}; read jobs: {}",
        config.scan_scheduler.slots(),
        config.performance.batch_jobs,
        config.performance.read_jobs
    );
    println!(
        "Literal index: {} files, {} bytes/file; LSP idle: {} seconds",
        config.performance.literal_index_files,
        config.performance.literal_index_file_bytes,
        config.performance.lsp_idle_seconds
    );
    println!(
        "Output ceiling: {:?}; per-tool defaults: {}",
        config.output.max_tool_output_tokens,
        config.output.tool_default_tokens.len()
    );
    println!(
        "Memory limit: {:?}; profiles: {}; multi-project: {}; telemetry: {}",
        config.memory.max_bytes,
        config.inspection_profiles.len(),
        config.multi_project,
        config.performance.telemetry
    );
    println!(
        "Command journal: {}; project quota: {}; per-command bytes: {}; retention seconds: {}",
        config.performance.command_journal,
        config.performance.command_cache_bytes,
        config.performance.command_log_bytes,
        config.performance.command_retention_seconds
    );
    println!(
        "Language backends: {:?}; max idle: {}; adaptive workers: {}; direct HTTP compression: {}",
        config.performance.lsp_backends,
        config.performance.lsp_idle_max,
        config.performance.adaptive_workers,
        config.performance.http_compression
    );
    let env = codex_free::environment::describe_environment(&config);
    println!(
        "Native tools: {}; schema SHA-256: {}",
        env.native_tool_count, env.native_schema_sha256
    );
}
