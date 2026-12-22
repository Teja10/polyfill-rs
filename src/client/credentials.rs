//! API credential creation, derivation and revocation.

use super::ClobClient;
use crate::auth::create_l1_headers;
use crate::errors::{PolyfillError, Result};
use crate::types::ApiCredentials;
use alloy_primitives::U256;
use reqwest::Method;
use serde::Deserialize;

/// Return a successful `response`, or an error without its body, which can echo keys other than
/// the one used for this request.
fn credential_response(
    response: reqwest::Response,
    failure: &'static str,
) -> Result<reqwest::Response> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(PolyfillError::rejection(&response, failure))
    }
}

impl ClobClient {
    /// Set API credentials
    pub fn set_api_creds(&mut self, api_creds: ApiCredentials) {
        self.api_creds = Some(api_creds);
    }

    /// Get API credentials (if set)
    pub fn get_api_creds(&self) -> Option<&ApiCredentials> {
        self.api_creds.as_ref()
    }

    /// Select the nonce used on subsequent credential creation and derivation requests.
    /// Changing sets invalidates cached credentials; no credentials are created or revoked here.
    pub fn set_credential_nonce(&mut self, nonce: U256) {
        if self.credential_nonce != nonce {
            self.credential_nonce = nonce;
            self.api_creds = None;
        }
    }

    /// Create credentials for the selected nonce, returning an error on any rejection.
    pub async fn create_api_key(&self) -> Result<ApiCredentials> {
        self.request_api_key(Method::POST, "/auth/api-key", "Failed to create API key")
            .await
    }

    async fn request_api_key(
        &self,
        method: Method,
        endpoint: &str,
        failure: &'static str,
    ) -> Result<ApiCredentials> {
        let headers = create_l1_headers(self.order_builder()?.signer(), self.credential_nonce)?;
        let url = self.endpoint_url(endpoint)?;
        let request = self.create_request_with_headers(method, url, headers);
        let response = credential_response(request.send().await?, failure)?;
        Ok(response.json().await?)
    }

    /// Derive credentials for the selected nonce; rejects missing auth and failed requests.
    pub async fn derive_api_key(&self) -> Result<ApiCredentials> {
        self.request_api_key(
            Method::GET,
            "/auth/derive-api-key",
            "Failed to derive API key",
        )
        .await
    }

    /// Create credentials for the selected nonce, or derive them if the exchange refuses with
    /// HTTP 400 or 409. Its refusal does not say whether the key already exists.
    ///
    /// # Errors
    ///
    /// Returns any other creation error without deriving. If deriving fails too, the error is
    /// that failure with the status of the refused creation added to its message.
    pub async fn create_or_derive_api_key(&self) -> Result<ApiCredentials> {
        let status = match self.create_api_key().await {
            Err(PolyfillError::Api {
                status: status @ (400 | 409),
                ..
            }) => status,
            result => return result,
        };
        self.derive_api_key().await.map_err(|mut error| {
            let refusal = format!("; creating one was refused first (HTTP {status})");
            match &mut error {
                PolyfillError::Api { message, .. }
                | PolyfillError::Network { message, .. }
                | PolyfillError::Parse { message, .. }
                | PolyfillError::Internal { message, .. } => message.push_str(&refusal),
                // A timeout has no message to extend, and is retryable like a network error.
                PolyfillError::Timeout => {
                    error = PolyfillError::network(
                        format!("Deriving an API key timed out{refusal}"),
                        PolyfillError::Timeout,
                    );
                },
                // The rest fail before anything is sent, so creation would have failed alike.
                _ => {},
            }
            error
        })
    }

    /// Get all API keys for the authenticated user
    pub async fn get_api_keys(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Reply {
            #[serde(rename = "apiKeys")]
            api_keys: Vec<String>,
        }
        let req = self.signed_request(Method::GET, "/auth/api-keys", None)?;
        let response = credential_response(req.send().await?, "Failed to get API keys")?;
        Ok(response.json::<Reply>().await?.api_keys)
    }

    /// Delete the current API key
    pub async fn delete_api_key(&self) -> Result<String> {
        let req = self.signed_request(Method::DELETE, "/auth/api-key", None)?;
        let response = credential_response(req.send().await?, "Failed to delete API key")?;
        Ok(response.text().await?)
    }
}

#[cfg(test)]
mod tests {
    use crate::client::tests::{
        create_test_client, create_test_client_with_auth, reconciliation_client,
    };
    use crate::{ApiCredentials, PolyfillError};
    use mockito::Server;
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_api_creds() {
        let mut client = create_test_client("https://test.example.com");
        assert!(client.api_creds.is_none());

        let api_creds = ApiCredentials {
            api_key: "test_key".to_string(),
            secret: "test_secret".to_string(),
            passphrase: "test_passphrase".to_string(),
        };

        client.set_api_creds(api_creds.clone());
        assert!(client.api_creds.is_some());
        assert_eq!(client.api_creds.unwrap().api_key, "test_key");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn credentials_reuse_nonce_until_explicit_rotation() {
        let mut server = Server::new_async().await;
        let mut client = create_test_client_with_auth(&server.url());
        for (nonce, status, body) in [
            ("0", 400, r#"{"error":"Could not create api key"}"#),
            ("41", 409, "not JSON"),
        ] {
            let create = server
                .mock("POST", "/auth/api-key")
                .match_header("poly_nonce", nonce)
                .with_status(status)
                .with_body(body)
                .expect(2)
                .create_async()
                .await;
            let derive = server
                .mock("GET", "/auth/derive-api-key")
                .match_header("poly_nonce", nonce)
                .with_body(r#"{"apiKey":"fixture","secret":"c3ludGhldGlj","passphrase":"fixture"}"#)
                .expect(2)
                .create_async()
                .await;
            for _ in 0..2 {
                let credentials = client.create_or_derive_api_key().await.unwrap();
                client.set_api_creds(credentials);
            }
            create.assert_async().await;
            derive.assert_async().await;
            client.set_credential_nonce(nonce.parse().unwrap());
            assert!(client.get_api_creds().is_some());
            client.set_credential_nonce(alloy_primitives::U256::from(41));
            if nonce == "0" {
                assert!(client.get_api_creds().is_none());
            }
        }
    }

    #[tokio::test]
    async fn key_management_errors_do_not_retain_rejected_credentials() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        for (method, path, expected) in [
            ("GET", "/auth/api-keys", "Failed to get API keys"),
            ("DELETE", "/auth/api-key", "Failed to delete API key"),
        ] {
            let mock = server
                .mock(method, path)
                .with_status(401)
                .with_header("retry-after", "5")
                .with_body(r#"{"owner":"fixture","other":"another-credential"}"#)
                .create_async()
                .await;
            let error = if method == "GET" {
                client.get_api_keys().await.unwrap_err()
            } else {
                client.delete_api_key().await.unwrap_err()
            };
            assert!(matches!(
                error,
                PolyfillError::Api { status: 401, message, retry_after: Some(delay) }
                    if message == expected && delay == Duration::from_secs(5)
            ));
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn credential_errors_only_retain_valid_retry_hints() {
        let mut server = Server::new_async().await;
        let client = create_test_client_with_auth(&server.url());
        for (hint, expected) in [
            ("passphrase-sentinel", None),
            ("18446744073709551616-sentinel", None),
            ("+7", None),
            ("Wednesday, 01-Jan-31T00:00:00 GMT", None),
            ("Wed, 01 Jan 2025 00:00:07 GMT", Some(Duration::ZERO)),
        ] {
            let mock = server
                .mock("POST", "/auth/api-key")
                .with_status(429)
                .with_header("retry-after", hint)
                .create_async()
                .await;
            let error = client.create_api_key().await.unwrap_err();
            assert!(!format!("{error:?} {error}").contains("sentinel"));
            assert!(matches!(
                error,
                PolyfillError::Api { status: 429, retry_after, .. } if retry_after == expected
            ));
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn malformed_successful_credentials_do_not_expose_secrets() {
        let mut server = Server::new_async().await;
        let sentinel = "credential-secret-sentinel";
        let body = json!(sentinel).to_string();
        let create = server
            .mock("POST", "/auth/api-key")
            .with_status(200)
            .with_body(&body)
            .create_async()
            .await;
        let derive = server
            .mock("GET", "/auth/derive-api-key")
            .with_status(200)
            .with_body(body)
            .create_async()
            .await;
        let client = create_test_client_with_auth(&server.url());

        for err in [
            client.create_api_key().await.unwrap_err(),
            client.derive_api_key().await.unwrap_err(),
        ] {
            assert!(matches!(err, PolyfillError::Parse { .. }));
            assert!(!format!("{err:?}").contains(sentinel));
            assert!(!err.to_string().contains(sentinel));
            assert!(std::error::Error::source(&err).is_none());
        }
        create.assert_async().await;
        derive.assert_async().await;
    }

    #[tokio::test]
    async fn failed_derivation_names_both_failures_without_their_bodies() {
        let mut server = Server::new_async().await;
        let create = server
            .mock("POST", "/auth/api-key")
            .with_status(400)
            .with_body(r#"{"error":"sensitive"}"#)
            .expect(2)
            .create_async()
            .await;
        let client = create_test_client_with_auth(&server.url());
        for (status, failure) in [
            (503, "Failed to derive API key"),
            (200, "HTTP response decoding failed"),
        ] {
            let derive = server
                .mock("GET", "/auth/derive-api-key")
                .with_status(status)
                .with_header("retry-after", "3")
                .with_body(r#""sensitive""#)
                .create_async()
                .await;
            let error = client.create_or_derive_api_key().await.unwrap_err();
            assert!(!format!("{error:?} {error}").contains("sensitive"));
            let text = error.to_string();
            assert!(
                text.contains(failure) && text.contains("HTTP 400"),
                "{text}"
            );
            match error {
                PolyfillError::Api { retry_after, .. } => {
                    assert_eq!((status, retry_after), (503, Some(Duration::from_secs(3))));
                },
                other => assert!(matches!(other, PolyfillError::Parse { .. })),
            }
            derive.assert_async().await;
        }
        create.assert_async().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_or_derive_api_key_derives_only_after_400_or_409() {
        for status in [401, 429, 503] {
            let mut server = Server::new_async().await;
            let create = server
                .mock("POST", "/auth/api-key")
                .with_status(status)
                .with_body(r#"{"error":"API key already exists"}"#)
                .expect(1)
                .create_async()
                .await;
            let derive = server
                .mock("GET", "/auth/derive-api-key")
                .expect(0)
                .create_async()
                .await;

            let client = create_test_client_with_auth(&server.url());
            let result = client.create_or_derive_api_key().await;
            assert!(matches!(
                result,
                Err(crate::errors::PolyfillError::Api {
                    status: actual,
                    message,
                    retry_after: None,
                }) if usize::from(actual) == status && message == "Failed to create API key"
            ));
            create.assert_async().await;
            derive.assert_async().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_create_or_derive_api_key() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "apiKey": "test-api-key-123",
            "secret": "test-secret-456",
            "passphrase": "test-passphrase"
        }"#;

        let create_mock = server
            .mock("POST", "/auth/api-key")
            .with_header("content-type", "application/json")
            .with_status(200)
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client_with_auth(&server.url());
        let result = client.create_or_derive_api_key().await;

        create_mock.assert_async().await;
        assert!(result.is_ok());
        let api_creds = result.unwrap();
        assert_eq!(api_creds.api_key, "test-api-key-123");
    }
}
