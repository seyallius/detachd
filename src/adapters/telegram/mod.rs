//! The Telegram Bot API adapter. Telegram-compatible services that speak the same
//! API, such as Rasagram, use it with a different endpoint.

pub mod credentials;
pub mod settings;

use crate::domain::{DomainError, ProviderInstanceId};
use settings::ApiEndpoint;

/// The provider instance of one bot on one endpoint. It is part of every stored
/// message association, so it is built from the endpoint and the bot's numeric
/// id only: rotating the secret keeps it, while another bot or endpoint gets its
/// own.
pub fn instance_id(endpoint: &ApiEndpoint, bot_id: u64) -> Result<ProviderInstanceId, DomainError> {
    ProviderInstanceId::new(format!("telegram:{}#{bot_id}", endpoint.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(endpoint: &str, bot: u64) -> String {
        let endpoint = ApiEndpoint::try_from(endpoint.to_owned()).unwrap();
        instance_id(&endpoint, bot).unwrap().to_string()
    }

    #[test]
    fn the_identity_is_stable_and_names_endpoint_and_bot() {
        assert_eq!(
            id("https://api.telegram.org", 1),
            "telegram:https://api.telegram.org#1"
        );
    }

    #[test]
    fn a_different_endpoint_or_bot_is_a_different_instance() {
        let official = id("https://api.telegram.org", 1);
        assert_ne!(official, id("https://api.telegram.org", 2));
        assert_ne!(official, id("https://rasagram.example", 1));
    }

    #[test]
    fn equivalent_spellings_of_one_endpoint_share_an_identity() {
        assert_eq!(
            id("https://rasagram.example/api/", 7),
            id("https://rasagram.example/api", 7)
        );
        assert_eq!(
            id("HTTPS://Rasagram.Example:443/", 7),
            id("https://rasagram.example", 7)
        );
    }

    #[test]
    fn meaningful_path_differences_separate_identities() {
        assert_ne!(
            id("https://rasagram.example/a", 7),
            id("https://rasagram.example/b", 7)
        );
    }
}
