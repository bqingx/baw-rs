use clap::Parser;

#[tokio::main]
async fn main() {
    let cli = baw_rs::cli::Cli::parse();
    if let Err(err) = baw_rs::cli::run(cli).await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}
