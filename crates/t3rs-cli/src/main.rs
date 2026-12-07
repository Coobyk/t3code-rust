use std::error::Error;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "t3rs=info,tower_http=info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("serve") | None => {
            let mut host = Some("127.0.0.1".to_owned());
            let mut port = 13773_u16;
            let mut index = 2;
            while index < args.len() {
                match args[index].as_str() {
                    "--host" if index + 1 < args.len() => {
                        host = Some(args[index + 1].clone());
                        index += 2;
                    }
                    "--port" if index + 1 < args.len() => {
                        port = args[index + 1].parse()?;
                        index += 2;
                    }
                    _ => index += 1,
                }
            }
            tracing::info!(
                host = host.as_deref().unwrap_or("0.0.0.0"),
                port,
                "starting T3RS development server"
            );
            t3rs_server::dev::serve_dev(host, port).await?;
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!("t3rs-cli serve [--host HOST] [--port PORT]");
        }
        Some(command) => return Err(format!("unknown command: {command}").into()),
    }
    Ok(())
}
