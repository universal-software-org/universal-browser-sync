use clap::ValueEnum;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Registration {
    /// Anyone can sign up.
    Open,
    /// No new accounts; existing ones keep working.
    Closed,
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_request_bytes: usize,
    pub max_records_per_batch: usize,
    pub max_record_bytes: usize,
    pub default_page_size: u32,
    pub max_page_size: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_request_bytes: 8 * 1024 * 1024,
            max_records_per_batch: 1000,
            max_record_bytes: 256 * 1024,
            default_page_size: 1000,
            max_page_size: 5000,
        }
    }
}

/// Runtime settings shared by all handlers.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Keys the fake prelogin salts handed out for unknown logins.
    pub server_secret: Vec<u8>,
    pub registration: Registration,
    pub limits: Limits,
}
