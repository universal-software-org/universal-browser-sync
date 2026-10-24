//! `ubs-store-conformance <url> <token>`: runs the conformance checks against
//! a storage service and exits non-zero if any fails.

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(url), Some(token)) = (
        args.next(),
        args.next()
            .or_else(|| std::env::var("UBS_STORE_TOKEN").ok()),
    ) else {
        eprintln!("usage: ubs-store-conformance <url> [token, or UBS_STORE_TOKEN]");
        return std::process::ExitCode::from(2);
    };
    let checks = ubs_store_conformance::run(&url, &token).await;
    let failed = checks.iter().filter(|c| c.outcome.is_err()).count();
    for check in &checks {
        match &check.outcome {
            Ok(()) => println!("pass  {}", check.name),
            Err(why) => println!("FAIL  {}: {why}", check.name),
        }
    }
    println!(
        "{} of {} checks passed",
        checks.len() - failed,
        checks.len()
    );
    if failed == 0 {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}
