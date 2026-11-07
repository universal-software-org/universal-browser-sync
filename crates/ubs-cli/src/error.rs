//! The client's error type.

use reqwest::StatusCode;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{status}: {error}: {message}")]
    Api {
        status: StatusCode,
        error: String,
        message: String,
        /// With `account_moved`: the cell the account is on now.
        cell: Option<String>,
    },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("CBOR: {0}")]
    Cbor(String),
    #[error(transparent)]
    Crypto(#[from] ubs_crypto::Error),
    /// Reading a file to send, or writing one received.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
    /// Checked locally, before anything was sent.
    #[error("wrong passphrase")]
    WrongPassphrase,
}

impl ClientError {
    /// The server's machine-readable error code, if this is an API error.
    pub fn code(&self) -> Option<&str> {
        match self {
            ClientError::Api { error, .. } => Some(error),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<StatusCode> {
        match self {
            ClientError::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Worth trying again: the network, the server or something in front of it
    /// failing for now.
    pub(crate) fn is_passing(&self) -> bool {
        match self {
            ClientError::Http(_) => true,
            ClientError::Api { status, .. } => {
                *status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
            }
            _ => false,
        }
    }

    /// The cell the account moved to (`421 account_moved`). The device carries on
    /// there with the same token secret; see [`Session::follow_move`].
    pub fn moved_to(&self) -> Option<&str> {
        match self {
            ClientError::Api {
                error,
                cell: Some(cell),
                ..
            } if error == "account_moved" && ubs_proto::cell::is_valid(cell) => Some(cell),
            _ => None,
        }
    }

    /// The account is being copied to another cell (`503 account_moving`);
    /// writes work again within seconds.
    pub fn is_moving(&self) -> bool {
        self.code() == Some("account_moving")
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;
