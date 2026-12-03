use std::process::ExitCode;

use clap::Parser;
use frankenphp_server::cli::{Cli, Command};
use frankenphp_server::{App, Config, logging};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();

    // php-cli forwards its arguments untouched, like upstream's DisableFlagParsing.
    if args.get(1).map(String::as_str) == Some("php-cli") {
        let mut argv = vec![args[0].clone()];
        argv.extend(args[2..].iter().cloned());
        let status = frankenphp::execute_script_cli(&argv[0], &argv);
        std::process::exit(status);
    }

    let cli = Cli::parse();
    match cli.command {
        Command::Version => {
            let php = frankenphp::php_version();
            println!(
                "rustfrankenphp v{} PHP {}",
                env!("CARGO_PKG_VERSION"),
                php.version
            );
            ExitCode::SUCCESS
        }
        Command::PhpCli { .. } => unreachable!("handled before parsing"),
        Command::Run { config } => {
            let parsed = match Config::from_file(&config) {
                Ok(parsed) => parsed,
                Err(e) => {
                    eprintln!("Error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            serve(parsed, Some(config))
        }
        Command::Reload { config, address } => {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    eprintln!("Error: cannot start the async runtime: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match runtime.block_on(frankenphp_server::cli::reload(&config, address.as_deref())) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("Error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::PhpServer(args) => match args.to_config() {
            Ok(config) => serve(config, None),
            Err(e) => {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

fn serve(config: Config, config_path: Option<std::path::PathBuf>) -> ExitCode {
    logging::init(config.log.format, &config.log.level);

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Error: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(async move {
        match App::start(config, config_path.as_deref()).await {
            Ok(app) => {
                app.run_until_signal().await;
                ExitCode::SUCCESS
            }
            Err(e) => {
                tracing::error!(error = %e, "startup failed");
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        }
    })
}
