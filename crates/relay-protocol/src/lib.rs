use serde::{Deserialize, Deserializer};

mod content;
mod error;
mod message;
mod request;
mod response;
mod stream;
mod tool;
mod version;

pub use content::*;
pub use error::*;
pub use message::*;
pub use request::*;
pub use response::*;
pub use stream::*;
pub use tool::*;
pub use version::*;

fn deserialize_empty_variant<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    // Serde ignores extra fields on internally tagged unit variants.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct EmptyVariant {}

    EmptyVariant::deserialize(deserializer)?;
    Ok(())
}
