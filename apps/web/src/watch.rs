//! `bilibi-web watch --instance NAME`, run every five minutes by
//! `bilibi-watch@NAME.timer`: asks the running instance's health address and
//! hands the answer to `base/monitor`. It works while the database is down.
use bilibi_base::monitor::{Answer, Memory, Monitor};
use bilibi_database::{Error, Result};
use bilibi_database_pool::Pool;
use std::{path::PathBuf, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

/// How long the health address may take.
const LIMIT: Duration = Duration::from_secs(10);

fn env(name: &str) -> Result<String> {
    std::env::var(name).map_err(|_| {
        eprintln!("{name} is not set");
        Error::Invalid
    })
}

/// A plain request to the instance's own listener, as Caddy would send it.
async fn ask(bind: &str, host: &str) -> Answer {
    let status = async {
        let mut stream = tokio::net::TcpStream::connect(bind).await.ok()?;
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n",
            crate::health::PATH
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut line = String::new();
        tokio::io::BufReader::new(stream)
            .read_line(&mut line)
            .await
            .ok()?;
        line.split_whitespace().nth(1).map(str::to_owned)
    };
    let status = tokio::time::timeout(LIMIT, status).await.ok().flatten();
    match status.as_deref() {
        Some("200") => Answer::Up,
        Some("503") => Answer::NoDatabase,
        _ => Answer::Silent,
    }
}

pub async fn watch(pool: &Pool, args: &[String]) -> Result<()> {
    let instance = match args {
        [flag, instance] if flag == "--instance" => instance,
        _ => {
            eprintln!("usage: bilibi-web watch --instance NAME");
            return Err(Error::Invalid);
        }
    };
    let (bind, origin) = (env("BIND_ADDR")?, env("APP_ORIGIN")?);
    let host = origin
        .split_once("://")
        .map(|(_, rest)| rest.trim_end_matches('/'))
        .ok_or(Error::Invalid)?;
    let runtime = PathBuf::from(env("RUNTIME_DIRECTORY")?);
    let app = crate::App::new(pool, &origin)?;
    let monitor = Monitor::from_services(&app.services, &origin)?;
    let memory = Memory {
        data: &std::env::current_dir().map_err(|_| Error::Internal)?,
        runtime: &runtime,
    };
    let answer = ask(&bind, host).await;
    monitor
        .watched(&mut pool.open(), memory, instance, answer)
        .await
}
