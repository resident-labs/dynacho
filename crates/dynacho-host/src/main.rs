#![forbid(unsafe_code)]

use dynacho_host::{
    DynachoHost, HostFileConfig, ResolvedConfig, ServeArgs, TOKEN_ENV_VAR, serve,
};
use tracing_subscriber::EnvFilter;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    let bin = args.first().map_or("dynacho-host", String::as_str);
    let Some(command) = args.get(1) else {
        print_usage(bin);
        std::process::exit(1);
    };

    match command.as_str() {
        "serve" => run_serve(&args[2..]).await?,
        other => {
            eprintln!("Unknown subcommand: {other}");
            print_usage(bin);
            std::process::exit(1);
        }
    }
    Ok(())
}

fn print_usage(bin: &str) {
    eprintln!(
        "Usage:\n  {bin} serve [--host 127.0.0.1] [--port 7420] [--connect-port port] [--data-dir path] [--config path] [--token secret] [--safe-mode] [--no-tunnel]"
    );
}

async fn run_serve(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let cli = ServeArgs::parse(args)?;
    let file_cfg = match cli.config.as_deref() {
        Some(path) => HostFileConfig::from_file(path)?,
        None => HostFileConfig::default(),
    };
    let env_token = std::env::var(TOKEN_ENV_VAR).ok();
    let resolved = ResolvedConfig::resolve(&cli, file_cfg, env_token)?;
    let host = DynachoHost::boot(&resolved).await?;
    println!("dynacho-host listening on http://{}", resolved.bind_addr);
    if let Some(port) = host.connect_port {
        println!("dynacho-host connect listening on http://127.0.0.1:{port}");
    }
    if let Some(git_bind) = host.git_bind {
        println!("dynacho-host git listening on http://{git_bind}");
    }
    serve(resolved.bind_addr, host, resolved.token).await?;
    Ok(())
}
