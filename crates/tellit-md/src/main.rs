//! CLI entrypoint for `tellit-md`.

use std::process::ExitCode;

use clap::Parser;
use tellit_md::{
    Cli, ServerConfig, ServerError, start_server, validate_target_file, wait_for_shutdown_signal,
};

fn run() -> Result<(), ServerError> {
    let cli = Cli::parse();

    // Validate the target Markdown file before spinning up the async runtime or binding a socket.
    let _ = validate_target_file(&cli.file)?;

    let config = ServerConfig::new(cli.file)
        .with_port(cli.port)
        .with_host(cli.host.as_deref())
        .with_keep_alive(cli.keep_alive);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async move {
        let running = start_server(config).await?;

        if running.is_external_bind() {
            eprintln!(
                "Warning: server is bound to external interface {}",
                running.addr
            );
        }
        eprintln!("tellit-md server listening on {}", running.url);
        eprintln!("Viewing: {}", running.target.display_path);
        if cli.keep_alive {
            eprintln!("Keep-alive mode: server stays running after browser tabs disconnect.");
        }
        if !cli.no_open
            && let Err(err) = open::that(&running.url)
        {
            eprintln!("Warning: failed to open browser automatically: {err}");
        }

        let shutdown_handle = running.shutdown_handle();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            shutdown_handle.shutdown();
        });

        running.wait().await
    })
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("Error: {err}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
