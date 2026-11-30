#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use dyna_ci_egress::{Limits, PublicDialer, bind_slot_listeners, serve};
use tokio::sync::watch;

struct Args {
    dir: PathBuf,
    slots: usize,
}

fn parse_args() -> Result<Args, String> {
    let mut dir: Option<PathBuf> = None;
    let mut slots: usize = 16;
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--dir requires a path".to_owned())?;
                dir = Some(PathBuf::from(val));
            }
            "--slots" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--slots requires a number".to_owned())?;
                slots = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --slots value: {raw}"))?;
                if slots == 0 {
                    return Err("--slots must be at least 1".to_owned());
                }
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let dir = dir.ok_or_else(|| "usage: dyna-ci-egress --dir <path> [--slots 16]".to_owned())?;
    Ok(Args { dir, slots })
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let listeners = match bind_slot_listeners(&args.dir, args.slots) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("failed to bind sockets: {err}");
            return ExitCode::FAILURE;
        }
    };
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        wait_for_shutdown().await;
        let _ = tx.send(true);
    });
    match serve(listeners, Arc::new(PublicDialer), Limits::default(), rx).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("egress proxy failed: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut stream) = sigterm {
                    stream.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
