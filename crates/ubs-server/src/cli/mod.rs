pub mod admin;
pub mod args;
pub mod serve;

pub fn check_server_secret(secret: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        secret.len() >= 32,
        "UBS_SERVER_SECRET must be at least 32 characters"
    );
    anyhow::ensure!(
        !secret.to_ascii_lowercase().contains("change-me"),
        "UBS_SERVER_SECRET is still the placeholder from .env.example; generate one with `openssl rand -base64 48`"
    );
    Ok(())
}
