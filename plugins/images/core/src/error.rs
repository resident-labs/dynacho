use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ImageError {
    #[error("invalid image name '{0}': must match ^[a-z0-9][a-z0-9_.-]{{0,63}}$")]
    InvalidName(String),

    #[error("invalid scope '{0}'")]
    InvalidScope(String),

    #[error("invalid file path '{0}'")]
    InvalidPath(String),

    #[error("image definition must contain Containerfile")]
    MissingContainerfile,

    #[error("invalid Containerfile recipe: {0}")]
    InvalidRecipe(String),

    #[error("invalid build arg '{0}'")]
    InvalidBaseArg(String),

    #[error("invalid file encoding: {0}")]
    InvalidEncoding(String),

    #[error("image definition is {bytes} bytes, over the limit of {limit} bytes")]
    ImageTooLarge { bytes: u64, limit: u64 },

    #[error("scope holds {count} images, over the limit of {limit}")]
    RoomImageLimit { count: usize, limit: usize },

    #[error("scope holds {bytes} bytes, over the limit of {limit} bytes")]
    RoomByteLimit { bytes: u64, limit: u64 },

    #[error("base image cycle detected at '{0}'")]
    BaseCycle(String),

    #[error("archive error: {0}")]
    Archive(String),
}
