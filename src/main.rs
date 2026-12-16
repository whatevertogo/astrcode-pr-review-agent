use anyhow::Result;
use astrcode_pr_review_agent::{Config, PrReviewExtension, poll_once, status_text};

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("s5r") | None => astrcode_extension_worker::run_stdio(PrReviewExtension::new())
            .await
            .map_err(|error| {
                anyhow::anyhow!("s5r worker failed: {} ({})", error.message, error.code)
            }),
        Some("review") => {
            astrcode_pr_review_agent::review_cli(std::env::args().skip(2).collect()).await
        }
        Some("poll") => {
            let config = Config::load()?;
            astrcode_pr_review_agent::discover_once(&config)?;
            poll_once(&config).await
        }
        Some("enqueue") => {
            astrcode_pr_review_agent::enqueue_cli(std::env::args().skip(2).collect())
        }
        Some("discover") => astrcode_pr_review_agent::discover_once(&Config::load()?),
        Some("status") if std::env::args().len() > 2 => {
            astrcode_pr_review_agent::mention_status_cli(std::env::args().skip(2).collect())
        }
        Some("status") => {
            let config = Config::load()?;
            println!("{}", status_text(&config)?);
            Ok(())
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!(
                "usage: astrcode-pr-review-agent [s5r|poll|discover|status [--comment-url \
                 URL]|enqueue --comment-url URL [--dry-run]|review --repo OWNER/REPO --pr NUMBER \
                 --output-dir PATH [--publish]]"
            );
            Ok(())
        }
        Some(other) => anyhow::bail!("unknown mode: {other}"),
    }
}
