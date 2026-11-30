use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GitHubError {
    #[error("GitHub request budget: paused")]
    Paused,
    #[error("{0}")]
    NotFound(String),
    #[error("GitHub HTTP {0}")]
    Http(u16),
    #[error("invalid repository {0:?}")]
    InvalidRepo(String),
    #[error("GitHub answer: {0}")]
    Decode(String),
    #[error("incomplete GitHub answer: {0}")]
    Incomplete(String),
    #[error("GitHub: {0}")]
    Api(String),
    #[error("GitHub {feed} feed: {message}")]
    FeedParse { feed: String, message: String },
    #[error("{0}")]
    Transport(String),
    #[error("cancelled")]
    Cancelled,
    #[error("{account}: {source}")]
    Account {
        account: String,
        #[source]
        source: Box<GitHubError>,
    },
}

impl GitHubError {
    pub fn not_found() -> Self {
        Self::NotFound("not found on GitHub".to_string())
    }

    pub fn not_found_detail(detail: impl Into<String>) -> Self {
        Self::NotFound(format!("not found on GitHub: {}", detail.into()))
    }

    pub fn is_paused(&self) -> bool {
        match self {
            Self::Paused => true,
            Self::Account { source, .. } => source.is_paused(),
            _ => false,
        }
    }

    pub fn is_not_found(&self) -> bool {
        match self {
            Self::NotFound(_) => true,
            Self::Account { source, .. } => source.is_not_found(),
            _ => false,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        match self {
            Self::Cancelled => true,
            Self::Account { source, .. } => source.is_cancelled(),
            _ => false,
        }
    }

    pub fn with_account(self, account: &str) -> Self {
        if account.is_empty() {
            return self;
        }
        Self::Account {
            account: account.to_string(),
            source: Box::new(self),
        }
    }
}
