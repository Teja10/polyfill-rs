//! High-performance Rust client for Polymarket
//!
//! This module provides a production-ready client for interacting with
//! Polymarket, optimized for high-frequency trading environments.

mod account;
mod credentials;
mod market_data;
mod trading;

use crate::auth::create_l2_headers;
use crate::errors::{parse_retry_after, PolyfillError, Result};
use crate::http_config::{
    create_colocated_client, create_internet_client, create_optimized_client,
};
use crate::orders::OrderBuilder;
use crate::Wallet;
use alloy_primitives::U256;
use alloy_signer_local::PrivateKeySigner;
use reqwest::header::{HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::Client;
use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

pub use trading::OrderArgs;

const FIRST_PAGE: &str = "MA==";

fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after(value, SystemTime::now())
}

async fn checked_response(
    response: reqwest::Response,
    auth: Option<(&ApiCreds, &HeaderValue)>,
) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = retry_after(&response);
    // Keep the HTTP status and server hint even if the error body is truncated.
    let mut message = response
        .text()
        .await
        .unwrap_or_else(|error| error.to_string());
    if let Some((creds, signature)) = auth {
        redact_error(&mut message, creds, signature);
    }
    Err(PolyfillError::Api {
        status: status.as_u16(),
        message,
        retry_after,
    })
}

/// Hide credentials, the request `signature` and order signatures echoed in `message`.
fn redact_error(message: &mut String, creds: &ApiCreds, signature: &HeaderValue) {
    const REDACTED: &str = "[redacted]";

    let signature = signature
        .to_str()
        .expect("L2 signatures are URL-safe Base64");
    for secret in [signature, &creds.api_key, &creds.passphrase, &creds.secret] {
        if !secret.is_empty() && message.contains(secret) {
            *message = message.replace(secret, REDACTED);
        }
    }

    // An order signature is 65 bytes of hex or longer. IDs are shorter: 32 bytes of hex, or at
    // most 78 decimal digits for a token.
    while let Some(proof) = message
        .split(|ch: char| !ch.is_ascii_hexdigit())
        .find(|run| run.len() >= 2 * 65)
    {
        *message = message.replacen(proof, REDACTED, 1);
    }
}

// Re-export types for compatibility
pub use crate::types::{ApiCredentials as ApiCreds, OrderType, Side};

/// Main client for interacting with Polymarket API
pub struct ClobClient {
    http_client: Client,
    pub base_url: String,
    credential_nonce: U256,
    api_creds: Option<ApiCreds>,
    order_builder: Option<OrderBuilder>,
}

impl ClobClient {
    /// Borrow the underlying HTTP client for custom requests without replacing its redirect policy.
    pub fn http_client(&self) -> &Client {
        &self.http_client
    }

    fn from_http(http_client: Client, host: &str) -> Self {
        Self {
            http_client,
            base_url: host.to_string(),
            credential_nonce: U256::ZERO,
            api_creds: None,
            order_builder: None,
        }
    }

    /// Create a client for `host` with balanced timeouts and connection pooling.
    ///
    /// # Panics
    /// Panics if the required non-redirecting HTTP transport cannot be initialized.
    pub fn new(host: &str) -> Self {
        let http_client =
            create_optimized_client().expect("A non-redirecting HTTP client is required");
        Self::from_http(http_client, host)
    }

    /// Create a client for `host` optimized for co-located environments.
    ///
    /// # Panics
    /// Panics if the required non-redirecting HTTP transport cannot be initialized.
    pub fn new_colocated(host: &str) -> Self {
        let http_client =
            create_colocated_client().expect("A non-redirecting HTTP client is required");
        Self::from_http(http_client, host)
    }

    /// Create a client for `host` optimized for internet connections.
    ///
    /// # Panics
    /// Panics if the required non-redirecting HTTP transport cannot be initialized.
    pub fn new_internet(host: &str) -> Self {
        let http_client =
            create_internet_client().expect("A non-redirecting HTTP client is required");
        Self::from_http(http_client, host)
    }

    /// Bind `private_key` and `wallet` to a Polygon client at `host`.
    /// Fails before signing on an invalid key, account pairing or HTTP setup.
    pub fn with_l1_headers(host: &str, private_key: &str, wallet: Wallet) -> Result<Self> {
        let signer = private_key
            .parse::<PrivateKeySigner>()
            .map_err(|_| PolyfillError::config("Invalid private key"))?;
        let order_builder = OrderBuilder::new(signer, wallet)?;
        Ok(Self {
            order_builder: Some(order_builder),
            ..Self::from_http(create_optimized_client()?, host)
        })
    }

    /// Attach `api_creds` to the specified wallet. Returns the same errors as `with_l1_headers`.
    pub fn with_l2_headers(
        host: &str,
        private_key: &str,
        wallet: Wallet,
        api_creds: ApiCreds,
    ) -> Result<Self> {
        let mut client = Self::with_l1_headers(host, private_key, wallet)?;
        client.set_api_creds(api_creds);
        Ok(client)
    }

    fn signer(&self) -> Option<&PrivateKeySigner> {
        self.order_builder.as_ref().map(OrderBuilder::signer)
    }

    fn order_builder(&self) -> Result<&OrderBuilder> {
        self.order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))
    }

    fn l2_auth(&self) -> Result<(&OrderBuilder, &ApiCreds)> {
        let builder = self.order_builder()?;
        let creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;
        Ok((builder, creds))
    }

    /// Send an unauthenticated GET for `endpoint`, failing on any status but success.
    async fn get(&self, endpoint: &str, query: &[(&str, &str)]) -> Result<reqwest::Response> {
        let request = self.http_client.get(self.endpoint_url(endpoint)?);
        checked_response(request.query(query).send().await?, None).await
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        Ok(self.get(endpoint, query).await?.json().await?)
    }

    async fn post_json<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        body: &(impl Serialize + ?Sized),
    ) -> Result<T> {
        let request = self.http_client.post(self.endpoint_url(endpoint)?);
        let response = checked_response(request.json(body).send().await?, None).await?;
        Ok(response.json().await?)
    }

    fn endpoint_url(&self, endpoint: &str) -> Result<reqwest::Url> {
        let base = self.base_url.trim_end_matches('/');
        Ok(reqwest::Url::parse(&format!("{base}{endpoint}"))?)
    }

    fn signed_request(
        &self,
        method: Method,
        endpoint: &str,
        body: Option<Vec<u8>>,
    ) -> Result<RequestBuilder> {
        let (builder, creds) = self.l2_auth()?;
        let url = self.endpoint_url(endpoint)?;
        let headers = create_l2_headers(
            builder.signer(),
            creds,
            method.as_str(),
            url.path(),
            body.as_deref(),
        )?;
        let req = self.create_request_with_headers(method, url, headers);
        Ok(match body {
            Some(bytes) => req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes),
            None => req,
        })
    }

    fn create_request_with_headers(
        &self,
        method: Method,
        url: reqwest::Url,
        headers: HashMap<&'static str, String>,
    ) -> RequestBuilder {
        let req = self.http_client.request(method, url);
        headers
            .into_iter()
            .fold(req, |r, (k, v)| r.header(HeaderName::from_static(k), v))
    }

    /// Send a signed `request` and return the reply with the signature its body could echo.
    async fn execute_signed(
        &self,
        request: RequestBuilder,
    ) -> reqwest::Result<(reqwest::Response, HeaderValue)> {
        let request = request.build()?;
        // HeaderValue shares its bytes, so this clone copies no data.
        let signature = request
            .headers()
            .get("poly_signature")
            .expect("Signed requests include a signature")
            .clone();
        Ok((self.http_client.execute(request).await?, signature))
    }

    async fn send_signed(&self, request: RequestBuilder) -> Result<reqwest::Response> {
        let (_, creds) = self.l2_auth()?;
        let (response, signature) = self.execute_signed(request).await?;
        checked_response(response, Some((creds, &signature))).await
    }

    async fn signed_json<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        Ok(self.send_signed(request).await?.json().await?)
    }
}

// Re-export types from the canonical location in types.rs
pub use crate::types::{
    ClobFeeDetails, ClobMarketDetails, ClobRewardRate, ClobRewards, ClobToken, Market,
    MarketOrderArgs, MarketsResponse, MidpointResponse, NegRiskResponse, OrderBookSummary,
    OrderSummary, PriceResponse, Rewards, SpreadResponse, TickSizeResponse, Token,
};

// Re-export for compatibility
pub type PolyfillClient = ClobClient;

#[cfg(test)]
mod tests {
    use super::ClobClient;
    use crate::{ApiCredentials, CancelScope, PolyfillError};
    use mockito::Server;
    use std::time::Duration;

    pub(super) fn reconciliation_client(url: &str) -> ClobClient {
        let mut client = create_test_client_with_auth(url);
        client.set_api_creds(ApiCredentials {
            api_key: "fixture".into(),
            secret: "dGVzdA==".into(),
            passphrase: "fixture".into(),
        });
        client
    }

    #[tokio::test]
    async fn signed_post_is_not_replayed_to_another_origin() {
        let mut origin = Server::new_async().await;
        let mut destination = Server::new_async().await;
        let client = reconciliation_client(&origin.url());
        let redirected = destination
            .mock("POST", "/orders-scoring")
            .expect(0)
            .create_async()
            .await;
        let redirect = origin
            .mock("POST", "/orders-scoring")
            .match_header("poly_api_key", "fixture")
            .match_body(r#"["order"]"#)
            .with_status(307)
            .with_header("location", &format!("{}/orders-scoring", destination.url()))
            .create_async()
            .await;
        assert!(matches!(
            client.are_orders_scoring(&["order"]).await,
            Err(PolyfillError::Api { status: 307, .. })
        ));
        redirect.assert_async().await;
        redirected.assert_async().await;
    }

    #[tokio::test]
    async fn signed_errors_keep_refusal_and_retry_hint_without_credential_echoes() {
        let mut server = Server::new_async().await;
        let mut client = create_test_client_with_auth(&server.url());
        client.set_api_creds(ApiCredentials {
            api_key: "fixture-owner".into(),
            passphrase: "fixture-passphrase".into(),
            secret: "dGVzdA==".into(),
        });
        let mock = server
            .mock("DELETE", "/order")
            .with_status(503)
            .with_header("retry-after", "7")
            .with_body(
                r#"{"error":"cancel-only","owner":"fixture-owner",
                "headers":{"poly_passphrase":"fixture-passphrase"},"detail":"echo: dGVzdA=="}"#,
            )
            .create_async()
            .await;
        let error = client
            .cancel(CancelScope::Order("order"))
            .await
            .unwrap_err();
        let rendered = format!("{error:?} {error}");
        for secret in ["fixture", "dGVzdA=="] {
            assert!(!rendered.contains(secret));
        }
        assert!(matches!(
            error,
            PolyfillError::Api { status: 503, message, retry_after: Some(delay) }
                if message.contains("cancel-only") && delay == Duration::from_secs(7)
        ));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn signed_rejections_hide_order_proofs_but_keep_the_reason_and_ids() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let proof = "ab".repeat(65);
        let envelope = "cd".repeat(300);
        let id = "ef".repeat(32);
        let token = "9".repeat(78);
        for (body, expected) in [
            (
                format!(r#"{{"error":"invalid order: {{\"signature\":\"0x{proof}\"}}"}}"#),
                r#"{"error":"invalid order: {\"signature\":\"0x[redacted]\"}"}"#.to_owned(),
            ),
            (
                format!("invalid signature 0x{envelope} and {proof}"),
                "invalid signature 0x[redacted] and [redacted]".to_owned(),
            ),
            (
                format!("order 0x{id} for {token}: invalid signature"),
                format!("order 0x{id} for {token}: invalid signature"),
            ),
        ] {
            let mock = server
                .mock("DELETE", "/order")
                .with_status(429)
                .with_header("retry-after", "18446744073709551616")
                .with_body(body)
                .create_async()
                .await;
            let error = client
                .cancel(CancelScope::Order("order"))
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                PolyfillError::Api { status: 429, message, retry_after: Some(Duration::MAX) }
                    if message == expected
            ));
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn signed_decode_errors_do_not_retain_echoed_api_keys() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/data/order/a")
            .with_body(r#""fixture""#)
            .create_async()
            .await;
        let client = reconciliation_client(&server.url());
        let error = client.get_order("a").await.unwrap_err();
        assert!(matches!(error, PolyfillError::Parse { .. }));
        assert!(!format!("{error:?} {error}").contains("fixture"));
        assert!(std::error::Error::source(&error).is_none());
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn transient_write_errors_keep_status_body_and_retry_after_without_replay() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        for (status, reason, seconds) in [
            (425, "restarting", Some(3)),
            (503, "cancel-only", Some(7)),
            (503, "unavailable", None),
        ] {
            let mut mock = server
                .mock("DELETE", "/order")
                .with_status(status)
                .with_body(reason)
                .expect(1);
            if let Some(delay) = seconds {
                mock = mock.with_header("retry-after", &delay.to_string());
            }
            let mock = mock.create_async().await;
            let err = client.cancel(CancelScope::Order("a")).await.unwrap_err();
            assert!(matches!(
                err,
                PolyfillError::Api { status: actual, message, retry_after }
                    if usize::from(actual) == status
                        && message == reason
                        && retry_after == seconds.map(Duration::from_secs)
            ));
            mock.assert_async().await;
        }
    }

    pub(super) fn create_test_client(base_url: &str) -> ClobClient {
        ClobClient::new(base_url)
    }

    pub(super) fn create_test_client_with_auth(base_url: &str) -> ClobClient {
        ClobClient::with_l1_headers(
            base_url,
            "0x1234567890123456789012345678901234567890123456789012345678901234",
            crate::Wallet::Eoa,
        )
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_client_creation() {
        let client = create_test_client("https://test.example.com");
        assert_eq!(client.base_url, "https://test.example.com");
        assert!(client.signer().is_none());
        assert!(client.api_creds.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_client_with_l1_headers() {
        let client = create_test_client_with_auth("https://test.example.com");
        assert_eq!(client.base_url, "https://test.example.com");
        assert!(client.signer().is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_client_with_l2_headers() {
        let api_creds = ApiCredentials {
            api_key: "test_key".to_string(),
            secret: "test_secret".to_string(),
            passphrase: "test_passphrase".to_string(),
        };

        let client = ClobClient::with_l2_headers(
            "https://test.example.com",
            "0x1234567890123456789012345678901234567890123456789012345678901234",
            crate::Wallet::Eoa,
            api_creds,
        )
        .unwrap();

        assert_eq!(client.base_url, "https://test.example.com");
        assert!(client.signer().is_some());
        assert!(client.api_creds.is_some());
    }

    #[test]
    fn test_client_url_validation() {
        let client = create_test_client("https://test.example.com");
        assert_eq!(client.base_url, "https://test.example.com");

        let client2 = create_test_client("http://localhost:8080");
        assert_eq!(client2.base_url, "http://localhost:8080");
    }

    #[test]
    fn test_client_configuration() {
        let client = create_test_client("https://test.example.com");

        // Test initial state
        assert!(client.signer().is_none());
        assert!(client.api_creds.is_none());

        // Test with auth
        let auth_client = create_test_client_with_auth("https://test.example.com");
        assert!(auth_client.signer().is_some());
    }
}
