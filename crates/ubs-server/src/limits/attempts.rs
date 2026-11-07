//! Caps on guessing, kept in the store so they hold however many servers share it.

use crate::AppState;
use crate::config::Limits;
use crate::error::ApiError;
use crate::store::{Store, ThrottleStore};

/// What a throttled attempt was guessing, for its limit and its metric.
#[derive(Clone, Copy)]
pub enum Guess {
    /// A passphrase, signing in.
    Login,
    /// The current passphrase, by a signed-in device (changing it, deleting the account).
    Passphrase,
    /// A recovery key.
    Recovery,
    /// An invite code.
    Invite,
}

impl Guess {
    pub const ALL: [Guess; 4] = [
        Guess::Login,
        Guess::Passphrase,
        Guess::Recovery,
        Guess::Invite,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Guess::Login => "login",
            Guess::Passphrase => "passphrase",
            Guess::Recovery => "recovery",
            Guess::Invite => "invite",
        }
    }

    fn max(self, limits: &Limits) -> u32 {
        match self {
            Guess::Invite => limits.rates.invite_failures_per_minute,
            _ => limits.rates.login_failures_per_minute,
        }
    }
}

/// Reserves an attempt under `key` in the store's throttle, shared by every
/// server on the store, refusing once this minute's are used up.
pub async fn take_attempt(state: &AppState, guess: Guess, key: &str) -> Result<(), ApiError> {
    if state
        .store
        .throttle_take(key, guess.max(&state.settings.limits))
        .await?
    {
        Ok(())
    } else {
        state.metrics.throttled(guess);
        Err(ApiError::TooManyAttempts)
    }
}

/// Settles an attempt [`take_attempt`] reserved, once its check has run. Only
/// a wrong guess keeps it. A success gives it back, and so does an error that
/// judged nothing (the server busy, the store unreachable), so a client that
/// retries a busy server isn't throttled for it. Best effort: failing to give
/// one back costs an attempt of this minute's, not the request.
pub async fn settle_attempt(store: &Store, key: &str, wrong_guess: bool) {
    if wrong_guess {
        return;
    }
    if let Err(e) = store.throttle_give_back(key).await {
        tracing::warn!(error = %e, "could not give back a throttle attempt");
    }
}

/// Runs a credential check under the throttle: reserves an attempt under `key`, runs `check`, and settles the attempt (only a result for
/// which `is_wrong_guess` is true keeps it).
pub async fn guarded<T, Fut>(
    state: &AppState,
    guess: Guess,
    key: &str,
    check: Fut,
    is_wrong_guess: impl FnOnce(&T) -> bool,
) -> Result<T, ApiError>
where
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    take_attempt(state, guess, key).await?;
    let checked = check.await;
    let wrong = matches!(&checked, Ok(value) if is_wrong_guess(value));
    settle_attempt(&state.store, key, wrong).await;
    checked
}
