mod cli;
mod codex;
mod config;
mod contracts;
mod runtime;
mod store;
mod workspace;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    cli::run().await
}
