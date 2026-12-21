//! High-performance Rust client for Polymarket
//!
//! This module provides a production-ready client for interacting with
//! Polymarket, optimized for high-frequency trading environments.

use crate::auth::{create_l1_headers, create_l2_headers};
use crate::errors::{PolyfillError, Result};
use crate::http_config::{
    create_colocated_client, create_internet_client, create_optimized_client, prewarm_connections,
    prewarm_order_endpoint,
};
use crate::orders::OrderBuilder;
use crate::types::{
    CancelResponse, CancelScope, OrderOptions, PostOrder, PostOrderArgs, SignedOrderRequest,
    SignedOrderWithHash, WssAuth,
};
use crate::{BalanceAsset, TradingApproval, Wallet};
use alloy_primitives::U256;
use alloy_signer_local::PrivateKeySigner;
use reqwest::header::HeaderName;
use reqwest::Client;
use reqwest::{Method, RequestBuilder};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

const BATCH_LIMIT: usize = 500;
const SIGNED_REJECTION: &str = "Authenticated request rejected";

// Derived structs also accept positional arrays. Require named fields on the wire without
// buffering a serde_json::Value or losing duplicate-field checks in the inner deserializer.
pub(crate) struct Object<T>(pub(crate) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<Object<T>>,
    next_cursor: String,
}

#[derive(serde::Serialize)]
struct TokenRequest<'a> {
    token_id: &'a str,
}

fn retry_after(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        // Validate the entire field before retaining it. Oversized delays still matter.
        .filter(|hint| {
            (!hint.is_empty() && hint.bytes().all(|byte| byte.is_ascii_digit()))
                || crate::errors::parse_retry_date(hint).is_some()
        })
        .map(str::to_owned)
}

async fn send(request: RequestBuilder) -> Result<reqwest::Response> {
    checked_response(request.send().await?, None).await
}

async fn checked_response(
    response: reqwest::Response,
    auth: Option<(&ApiCreds, &reqwest::header::HeaderValue)>,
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
        let signature = signature
            .to_str()
            .expect("L2 signatures are URL-safe Base64");
        redact_error(&mut message, creds, signature);
    }
    Err(PolyfillError::Api {
        status: status.as_u16(),
        message,
        error_code: None,
        retry_after,
    })
}

fn redact_error(message: &mut String, creds: &ApiCreds, signature: &str) {
    // A diagnostic can contain another quoted JSON document, including escaped field
    // names or credentials. Never try to recover a safe fragment of such a payload.
    // Bare order signatures are 65 bytes of hex or a longer deposit-wallet envelope.
    if message.contains('\\')
        || message.contains(signature)
        || message
            .as_bytes()
            .windows(b"signature".len())
            .any(|word| word.eq_ignore_ascii_case(b"signature"))
        || message
            .split(|ch: char| !ch.is_ascii_hexdigit())
            .any(|hex| hex.len() >= 2 * 65)
    {
        *message = SIGNED_REJECTION.into();
        return;
    }

    for secret in [&creds.api_key, &creds.passphrase, &creds.secret] {
        if !secret.is_empty() && message.contains(secret) {
            *message = message.replace(secret, "[redacted]");
        }
    }
}

fn credential_response(
    response: reqwest::Response,
    failure: &'static str,
) -> Result<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    // Credential endpoints can echo keys other than the one used for this request.
    Err(PolyfillError::Api {
        status: response.status().as_u16(),
        message: failure.into(),
        error_code: None,
        retry_after: retry_after(&response),
    })
}

// Re-export types for compatibility
pub use crate::types::{ApiCredentials as ApiCreds, OrderType, Side};

// Compatibility types
#[derive(Debug)]
pub struct OrderArgs {
    pub token_id: String,
    pub price: Decimal,
    pub size: Decimal,
    pub side: Side,
}

impl OrderArgs {
    pub fn new(token_id: &str, price: Decimal, size: Decimal, side: Side) -> Self {
        Self {
            token_id: token_id.to_string(),
            price,
            size,
            side,
        }
    }
}

impl Default for OrderArgs {
    fn default() -> Self {
        Self {
            token_id: "".to_string(),
            price: Decimal::ZERO,
            size: Decimal::ZERO,
            side: Side::BUY,
        }
    }
}

/// Main client for interacting with Polymarket API
pub struct ClobClient {
    http_client: Client,
    pub base_url: String,
    chain_id: u64,
    credential_nonce: U256,
    api_creds: Option<ApiCreds>,
    order_builder: Option<OrderBuilder>,
    #[allow(dead_code)]
    dns_cache: Option<std::sync::Arc<crate::dns_cache::DnsCache>>,
    #[allow(dead_code)]
    connection_manager: Option<std::sync::Arc<crate::connection_manager::ConnectionManager>>,
    #[allow(dead_code)]
    buffer_pool: std::sync::Arc<crate::buffer_pool::BufferPool>,
}

#[derive(Debug, Deserialize)]
struct MarketByTokenResponse {
    condition_id: String,
}

impl ClobClient {
    /// Borrow the underlying HTTP client for custom requests without replacing its redirect policy.
    pub fn http_client(&self) -> &Client {
        &self.http_client
    }

    /// Create a client for `host` with connection management and buffer pooling.
    /// Only a multi-thread Tokio runtime prewarms the DNS cache and buffers.
    ///
    /// # Panics
    /// Panics if the required non-redirecting HTTP transport cannot be initialized.
    pub fn new(host: &str) -> Self {
        let optimized_client =
            create_optimized_client().expect("A non-redirecting HTTP client is required");

        // A current-thread runtime cannot hand off its tasks during block_in_place.
        let prewarm_runtime = tokio::runtime::Handle::try_current()
            .ok()
            .filter(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
        let dns_cache = prewarm_runtime.as_ref().and_then(|handle| {
            tokio::task::block_in_place(|| {
                handle.block_on(async {
                    let cache = crate::dns_cache::DnsCache::new().await.ok()?;
                    let hostname = host
                        .trim_start_matches("https://")
                        .trim_start_matches("http://")
                        .split('/')
                        .next()?;
                    cache.prewarm(hostname).await.ok()?;
                    Some(std::sync::Arc::new(cache))
                })
            })
        });

        // Initialize connection manager
        let connection_manager = Some(std::sync::Arc::new(
            crate::connection_manager::ConnectionManager::new(
                optimized_client.clone(),
                host.to_string(),
            ),
        ));

        // Initialize buffer pool (512KB buffers, pool of 10)
        let buffer_pool = std::sync::Arc::new(crate::buffer_pool::BufferPool::new(512 * 1024, 10));

        if let Some(handle) = prewarm_runtime {
            let pool_clone = buffer_pool.clone();
            handle.spawn(async move {
                pool_clone.prewarm(3).await;
            });
        }

        Self {
            http_client: optimized_client,
            base_url: host.to_string(),
            chain_id: 137, // Default to Polygon
            credential_nonce: U256::ZERO,
            api_creds: None,
            order_builder: None,
            dns_cache,
            connection_manager,
            buffer_pool,
        }
    }

    /// Create a client for `host` optimized for co-located environments.
    ///
    /// # Panics
    /// Panics if the required non-redirecting HTTP transport cannot be initialized.
    pub fn new_colocated(host: &str) -> Self {
        let http_client =
            create_colocated_client().expect("A non-redirecting HTTP client is required");

        let connection_manager = Some(std::sync::Arc::new(
            crate::connection_manager::ConnectionManager::new(
                http_client.clone(),
                host.to_string(),
            ),
        ));
        let buffer_pool = std::sync::Arc::new(crate::buffer_pool::BufferPool::new(512 * 1024, 10));

        Self {
            http_client,
            base_url: host.to_string(),
            chain_id: 137,
            credential_nonce: U256::ZERO,
            api_creds: None,
            order_builder: None,
            dns_cache: None,
            connection_manager,
            buffer_pool,
        }
    }

    /// Create a client for `host` optimized for internet connections.
    ///
    /// # Panics
    /// Panics if the required non-redirecting HTTP transport cannot be initialized.
    pub fn new_internet(host: &str) -> Self {
        let http_client =
            create_internet_client().expect("A non-redirecting HTTP client is required");

        let connection_manager = Some(std::sync::Arc::new(
            crate::connection_manager::ConnectionManager::new(
                http_client.clone(),
                host.to_string(),
            ),
        ));
        let buffer_pool = std::sync::Arc::new(crate::buffer_pool::BufferPool::new(512 * 1024, 10));

        Self {
            http_client,
            base_url: host.to_string(),
            chain_id: 137,
            credential_nonce: U256::ZERO,
            api_creds: None,
            order_builder: None,
            dns_cache: None,
            connection_manager,
            buffer_pool,
        }
    }

    /// Bind `private_key` and `wallet` to a Polygon client at `host`.
    /// Fails before signing on an invalid key, account pairing, unsupported chain or HTTP setup.
    pub fn with_l1_headers(
        host: &str,
        private_key: &str,
        chain_id: u64,
        wallet: Wallet,
    ) -> Result<Self> {
        if chain_id != 137 {
            return Err(PolyfillError::config(
                "Only Polygon authentication is supported",
            ));
        }
        let signer = private_key
            .parse::<PrivateKeySigner>()
            .map_err(|_| PolyfillError::config("Invalid private key"))?;
        let order_builder = OrderBuilder::new(signer, wallet)?;
        let http_client = create_optimized_client()?;

        // Initialize infrastructure modules
        let dns_cache = None; // Skip DNS cache for simplicity in this constructor
        let connection_manager = Some(std::sync::Arc::new(
            crate::connection_manager::ConnectionManager::new(
                http_client.clone(),
                host.to_string(),
            ),
        ));
        let buffer_pool = std::sync::Arc::new(crate::buffer_pool::BufferPool::new(512 * 1024, 10));

        Ok(Self {
            http_client,
            base_url: host.to_string(),
            chain_id,
            credential_nonce: U256::ZERO,
            api_creds: None,
            order_builder: Some(order_builder),
            dns_cache,
            connection_manager,
            buffer_pool,
        })
    }

    /// Attach `api_creds` to the specified wallet. Returns the same errors as `with_l1_headers`.
    pub fn with_l2_headers(
        host: &str,
        private_key: &str,
        chain_id: u64,
        wallet: Wallet,
        api_creds: ApiCreds,
    ) -> Result<Self> {
        let mut client = Self::with_l1_headers(host, private_key, chain_id, wallet)?;
        client.set_api_creds(api_creds);
        Ok(client)
    }

    fn signer(&self) -> Option<&PrivateKeySigner> {
        self.order_builder.as_ref().map(OrderBuilder::signer)
    }

    fn l2_auth(&self) -> Result<(&OrderBuilder, &ApiCreds)> {
        let builder = self
            .order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;
        let creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;
        Ok((builder, creds))
    }

    fn l2_config(&self) -> Result<(&OrderBuilder, &ApiCreds)> {
        let builder = self
            .order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::config("Signer not configured"))?;
        let creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::config("API credentials not configured"))?;
        Ok((builder, creds))
    }

    /// Set API credentials
    pub fn set_api_creds(&mut self, api_creds: ApiCreds) {
        self.api_creds = Some(api_creds);
    }

    /// Get API credentials (if set)
    pub fn get_api_creds(&self) -> Option<&ApiCreds> {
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

    /// Resolve the funding account's required approvals; fails without a wallet or CTF risk.
    pub fn trading_approval(&self, side: Side, options: &OrderOptions) -> Result<TradingApproval> {
        self.order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Wallet not set"))?
            .trading_approval(side, options)
    }

    /// Start background keep-alive to maintain warm connection
    /// Sends periodic lightweight requests to prevent connection drops
    pub async fn start_keepalive(&self, interval: std::time::Duration) {
        if let Some(manager) = &self.connection_manager {
            manager.start_keepalive(interval).await;
        }
    }

    /// Stop keep-alive background task
    pub async fn stop_keepalive(&self) {
        if let Some(manager) = &self.connection_manager {
            manager.stop_keepalive().await;
        }
    }

    /// Pre-warm connections to reduce first-request latency (GET only)
    pub async fn prewarm_connections(&self) -> Result<()> {
        prewarm_connections(&self.http_client, &self.base_url)
            .await
            .map_err(|e| {
                PolyfillError::network(format!("Failed to prewarm connections: {}", e), e)
            })?;
        Ok(())
    }

    /// Pre-warm the order endpoint specifically for consistent ~330ms order submission latency
    /// This warms both GET and POST paths to ensure subsequent orders are fast
    pub async fn prewarm_order_submission(&self) -> Result<()> {
        prewarm_order_endpoint(&self.http_client, &self.base_url)
            .await
            .map_err(|e| {
                PolyfillError::network(format!("Failed to prewarm order endpoint: {}", e), e)
            })?;
        Ok(())
    }

    /// Get the wallet address
    pub fn get_address(&self) -> Option<String> {
        use alloy_primitives::hex;
        self.signer()
            .map(|s| hex::encode_prefixed(s.address().as_slice()))
    }

    /// Return USER WebSocket authentication or an error if L2 credentials are not set.
    /// Public market data does not require authentication.
    pub fn create_wss_auth(&self) -> Result<WssAuth> {
        let creds = self
            .get_api_creds()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;
        Ok(WssAuth {
            api_key: creds.api_key.clone(),
            secret: creds.secret.clone(),
            passphrase: creds.passphrase.clone(),
        })
    }

    /// Derive the Polymarket proxy wallet address from the signer's EOA
    ///
    /// On Polymarket, users trade through proxy wallets created via CREATE2.
    /// This computes the deterministic proxy address for the current signer.
    pub fn derive_proxy_address(&self) -> Option<String> {
        use alloy_primitives::{keccak256, Address, B256};

        // Polymarket Proxy Factory on Polygon
        const PROXY_FACTORY: &str = "0xaB45c5A4B0c941a2F231C04C3f49182e1A254052";
        const PROXY_INIT_CODE_HASH: &str =
            "0xd21df8dc65880a8606f09fe0ce3df9b8869287ab0b058be05aa9e8af6330a00b";

        let signer = self.signer()?;
        let eoa = signer.address();

        // salt = keccak256(abi.encodePacked(eoa))
        // For a single address, encodePacked is just the 20-byte address
        let salt = keccak256(eoa.as_slice());

        // CREATE2 address = keccak256(0xff ++ factory ++ salt ++ init_code_hash)[12:]
        let factory: Address = PROXY_FACTORY.parse().ok()?;
        let init_code_hash: B256 = PROXY_INIT_CODE_HASH.parse().ok()?;

        let mut data = [0u8; 85];
        data[0] = 0xff;
        data[1..21].copy_from_slice(factory.as_slice());
        data[21..53].copy_from_slice(salt.as_slice());
        data[53..85].copy_from_slice(init_code_hash.as_slice());

        let hash = keccak256(data);
        let proxy_address = Address::from_slice(&hash[12..]);

        Some(proxy_address.to_checksum(None))
    }

    /// Get the collateral token address for the current chain
    pub fn get_collateral_address(&self) -> Option<String> {
        let config = crate::orders::get_contract_config(self.chain_id, false)?;
        Some(config.collateral)
    }

    /// Get the conditional tokens contract address for the current chain
    pub fn get_conditional_address(&self) -> Option<String> {
        let config = crate::orders::get_contract_config(self.chain_id, false)?;
        Some(config.conditional_tokens)
    }

    /// Get the exchange contract address for the current chain
    pub fn get_exchange_address(&self) -> Option<String> {
        let config = crate::orders::get_contract_config(self.chain_id, false)?;
        Some(config.exchange)
    }

    /// Test basic connectivity
    pub async fn get_ok(&self) -> bool {
        match self
            .http_client
            .get(format!("{}/ok", self.base_url))
            .send()
            .await
        {
            Ok(response) => response.status().is_success(),
            Err(_) => false,
        }
    }

    /// Get server time
    pub async fn get_server_time(&self) -> Result<u64> {
        let response = send(self.http_client.get(format!("{}/time", self.base_url))).await?;

        let time_text = response.text().await?;
        let timestamp = time_text
            .trim()
            .parse::<u64>()
            .map_err(|e| PolyfillError::parse(format!("Invalid timestamp format: {}", e), None))?;

        Ok(timestamp)
    }

    /// Get order book for a token
    pub async fn get_order_book(&self, token_id: &str) -> Result<OrderBookSummary> {
        let response = send(
            self.http_client
                .get(format!("{}/book", self.base_url))
                .query(&[("token_id", token_id)]),
        )
        .await?;

        let order_book: OrderBookSummary = response.json().await?;
        Ok(order_book)
    }

    /// Get midpoint for a token
    pub async fn get_midpoint(&self, token_id: &str) -> Result<MidpointResponse> {
        let response = send(
            self.http_client
                .get(format!("{}/midpoint", self.base_url))
                .query(&[("token_id", token_id)]),
        )
        .await?;

        let midpoint: MidpointResponse = response.json().await?;
        Ok(midpoint)
    }

    /// Get spread for a token
    pub async fn get_spread(&self, token_id: &str) -> Result<SpreadResponse> {
        let response = send(
            self.http_client
                .get(format!("{}/spread", self.base_url))
                .query(&[("token_id", token_id)]),
        )
        .await?;

        let spread: SpreadResponse = response.json().await?;
        Ok(spread)
    }

    /// Return available spreads by token ID. A failed batch returns an error.
    pub async fn get_spreads(&self, token_ids: &[String]) -> Result<HashMap<String, Decimal>> {
        self.token_values("/spreads", token_ids).await
    }

    /// Get the best bid (BUY) or ask (SELL) for a token.
    pub async fn get_price(&self, token_id: &str, side: Side) -> Result<PriceResponse> {
        let response = send(
            self.http_client
                .get(format!("{}/price", self.base_url))
                .query(&[("token_id", token_id), ("side", side.as_str())]),
        )
        .await?;

        let price: PriceResponse = response.json().await?;
        Ok(price)
    }

    /// Get tick size for a token
    pub async fn get_tick_size(&self, token_id: &str) -> Result<Decimal> {
        let response = send(
            self.http_client
                .get(format!("{}/tick-size", self.base_url))
                .query(&[("token_id", token_id)]),
        )
        .await?;

        let tick_size_response: Value = response.json().await?;
        let tick_size = tick_size_response["minimum_tick_size"]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            .or_else(|| {
                tick_size_response["minimum_tick_size"]
                    .as_f64()
                    .map(|f| Decimal::from_f64(f).unwrap_or(Decimal::ZERO))
            })
            .ok_or_else(|| PolyfillError::parse("Invalid tick size format", None))?;

        Ok(tick_size)
    }

    /// Get typed V2 CLOB market details by condition id
    pub async fn get_clob_market_info(
        &self,
        condition_id: &str,
    ) -> Result<crate::types::ClobMarketDetails> {
        let response = send(
            self.http_client
                .get(format!("{}/clob-markets/{}", self.base_url, condition_id)),
        )
        .await?;

        Ok(response.json().await?)
    }

    /// Create credentials for the selected nonce, returning an error on any rejection.
    pub async fn create_api_key(&self) -> Result<ApiCreds> {
        self.request_api_key(false).await
    }

    async fn credential_request(
        &self,
        method: Method,
        endpoint: &str,
    ) -> Result<reqwest::Response> {
        let signer = self
            .signer()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;
        let headers = create_l1_headers(signer, self.credential_nonce)?;
        let url = self.endpoint_url(endpoint)?;
        let request = self.create_request_with_headers(method, url, headers.into_iter());
        Ok(request.send().await?)
    }

    async fn request_api_key(&self, derive_if_existing: bool) -> Result<ApiCreds> {
        let response = self
            .credential_request(Method::POST, "/auth/api-key")
            .await?;
        if response.status().is_success() {
            return decode_api_credentials(response).await;
        }

        let status = response.status().as_u16();
        let retry_after = retry_after(&response);
        // Never propagate a rejection body or its decoding error: either may echo secrets.
        if derive_if_existing
            && matches!(status, 400 | 409)
            && response
                .bytes()
                .await
                .is_ok_and(|body| is_existing_api_key(&body))
        {
            return self.derive_api_key().await;
        }
        Err(PolyfillError::Api {
            status,
            message: "Failed to create API key".into(),
            error_code: None,
            retry_after,
        })
    }

    /// Derive credentials for the selected nonce; rejects missing auth and failed requests.
    pub async fn derive_api_key(&self) -> Result<ApiCreds> {
        let response = self
            .credential_request(Method::GET, "/auth/derive-api-key")
            .await?;
        decode_api_credentials(credential_response(response, "Failed to derive API key")?).await
    }

    /// Create credentials for the selected nonce or derive after a duplicate-key response.
    /// Propagates transport and other API errors without issuing another request.
    pub async fn create_or_derive_api_key(&self) -> Result<ApiCreds> {
        self.request_api_key(true).await
    }

    /// Get all API keys for the authenticated user
    pub async fn get_api_keys(&self) -> Result<Vec<String>> {
        let req = self.signed_request(self.l2_config()?, Method::GET, "/auth/api-keys", None)?;
        let response = credential_response(req.send().await?, "Failed to get API keys")?;
        let Object(api_keys_response): Object<crate::types::ApiKeysResponse> = response
            .json()
            .await
            .map_err(|_| PolyfillError::parse("Invalid API keys response", None))?;

        Ok(api_keys_response.api_keys)
    }

    /// Delete the current API key
    pub async fn delete_api_key(&self) -> Result<String> {
        let req = self.signed_request(self.l2_config()?, Method::DELETE, "/auth/api-key", None)?;
        let response = credential_response(req.send().await?, "Failed to delete API key")?;
        Ok(response.text().await?)
    }

    fn endpoint_url(&self, endpoint: &str) -> Result<reqwest::Url> {
        let base = self.base_url.trim_end_matches('/');
        Ok(reqwest::Url::parse(&format!("{base}{endpoint}"))?)
    }

    fn signed_request(
        &self,
        (builder, creds): (&OrderBuilder, &ApiCreds),
        method: Method,
        endpoint: &str,
        body: Option<Vec<u8>>,
    ) -> Result<RequestBuilder> {
        let url = self.endpoint_url(endpoint)?;
        let headers = create_l2_headers(
            builder.signer(),
            creds,
            method.as_str(),
            url.path(),
            body.as_deref(),
        )?;
        let req = self.create_request_with_headers(method, url, headers.into_iter());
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
        headers: impl Iterator<Item = (&'static str, String)>,
    ) -> RequestBuilder {
        let req = self.http_client.request(method, url);
        headers.fold(req, |r, (k, v)| r.header(HeaderName::from_static(k), v))
    }

    async fn send_signed(&self, request: RequestBuilder) -> Result<reqwest::Response> {
        let request = request.build()?;
        // HeaderValue shares its bytes; retain the per-request signature without copying the body.
        let signature = request
            .headers()
            .get("poly_signature")
            .expect("Signed requests include a signature")
            .clone();
        let response = self.http_client.execute(request).await?;
        let creds = self
            .api_creds
            .as_ref()
            .expect("Signed requests require API credentials");
        checked_response(response, Some((creds, &signature))).await
    }

    /// Get neg risk for a token
    pub async fn get_neg_risk(&self, token_id: &str) -> Result<bool> {
        let response = send(
            self.http_client
                .get(format!("{}/neg-risk", self.base_url))
                .query(&[("token_id", token_id)]),
        )
        .await?;

        let neg_risk_response: Value = response.json().await?;
        let neg_risk = neg_risk_response["neg_risk"]
            .as_bool()
            .ok_or_else(|| PolyfillError::parse("Invalid neg risk format", None))?;

        Ok(neg_risk)
    }

    /// Get filled order options
    async fn get_filled_order_options(
        &self,
        token_id: &str,
        options: &OrderOptions,
    ) -> Result<OrderOptions> {
        if options.tick_size.is_some() && options.minimum_order_size.is_some() {
            let neg_risk = match (options.protocol, options.neg_risk) {
                (crate::types::OrderProtocol::Ctf, None) => {
                    Some(self.get_neg_risk(token_id).await?)
                },
                (_, value) => value,
            };
            return Ok(OrderOptions {
                neg_risk,
                ..*options
            });
        }
        let response = send(
            self.http_client
                .get(format!("{}/markets-by-token/{}", self.base_url, token_id)),
        )
        .await?;
        let token_market: MarketByTokenResponse = response.json().await?;
        let market = self
            .get_clob_market_info(&token_market.condition_id)
            .await?;
        let mut resolved = market.order_options(&token_market.condition_id, token_id)?;
        if options.protocol != resolved.protocol
            || options
                .tick_size
                .is_some_and(|tick| tick != market.minimum_tick_size)
            || options
                .minimum_order_size
                .is_some_and(|min| min != market.minimum_order_size)
            || (options.protocol == crate::types::OrderProtocol::Ctf
                && options.neg_risk.is_some()
                && options.neg_risk != resolved.neg_risk)
        {
            return Err(PolyfillError::validation(
                "Order options conflict with market metadata",
            ));
        }
        resolved.builder = options.builder;
        resolved.minimum_market_buy_cash = options.minimum_market_buy_cash;
        Ok(resolved)
    }

    /// Sign `order_args` with Unix `expiration` (zero for GTC) and `options`.
    /// Fetches missing tick or size limits and rejects conflicting metadata before signing.
    pub async fn create_order(
        &self,
        order_args: &OrderArgs,
        expiration: u64,
        options: &OrderOptions,
    ) -> Result<SignedOrderWithHash> {
        let order_builder = self
            .order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Order builder not initialized"))?;

        let create_order_options = self
            .get_filled_order_options(&order_args.token_id, options)
            .await?;

        order_builder.create_order(self.chain_id, order_args, expiration, &create_order_options)
    }

    /// Sign a market BUY for the USD amount in `order_args`.
    /// Requires `options.minimum_market_buy_cash` and sufficient ask liquidity.
    pub async fn create_market_order(
        &self,
        order_args: &crate::types::MarketOrderArgs,
        options: &OrderOptions,
    ) -> Result<SignedOrderWithHash> {
        let order_builder = self
            .order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Order builder not initialized"))?;

        if options.minimum_market_buy_cash.is_none() {
            return Err(PolyfillError::validation("Missing minimum market buy cash"));
        }
        let mut book = self.get_order_book(&order_args.token_id).await?;
        if book.asset_id != order_args.token_id
            || options.tick_size.is_some_and(|tick| tick != book.tick_size)
            || book.protocol != options.protocol
            || options.neg_risk.is_some_and(|risk| risk != book.neg_risk)
        {
            return Err(PolyfillError::validation(
                "Order book conflicts with market options",
            ));
        }
        let create_order_options = OrderOptions {
            tick_size: Some(book.tick_size),
            neg_risk: Some(book.neg_risk),
            ..*options
        };
        book.asks.sort_unstable_by_key(|ask| ask.price);
        let price = order_builder.calculate_market_price(&book.asks, order_args.amount)?;
        order_builder.create_market_order(self.chain_id, order_args, price, &create_order_options)
    }

    /// Post an order to the exchange
    pub async fn post_order(
        &self,
        order: SignedOrderRequest,
        order_type: OrderType,
    ) -> Result<Value> {
        self.post_order_with_options(order, order_type, false).await
    }

    /// Post a signed order with post_only option
    /// If post_only is true, the order will only rest on the book and reject if it would cross the spread
    pub async fn post_order_with_options(
        &self,
        order: SignedOrderRequest,
        order_type: OrderType,
        post_only: bool,
    ) -> Result<Value> {
        let auth @ (_, creds) = self.l2_auth()?;
        let body = PostOrder::new(order, creds.api_key.clone(), order_type, post_only)?;
        self.post_order_body(auth, "/order", &body).await
    }

    /// Post multiple signed orders in one request.
    ///
    /// This uses the CLOB batch endpoint (`POST /orders`) and returns
    /// the raw JSON payload so callers can inspect per-order outcomes.
    pub async fn post_orders(&self, args: &[PostOrderArgs]) -> Result<Value> {
        if args.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }

        let auth @ (_, creds) = self.l2_auth()?;
        let now = crate::types::unix_seconds()?;
        let body = args
            .iter()
            .map(|a| {
                PostOrder::at(
                    a.order.clone(),
                    creds.api_key.clone(),
                    a.order_type,
                    a.post_only,
                    now,
                )
            })
            .collect::<Result<Vec<_>>>()?;

        self.post_order_body(auth, "/orders", &body).await
    }

    async fn post_order_body(
        &self,
        auth: (&OrderBuilder, &ApiCreds),
        endpoint: &str,
        body: &impl serde::Serialize,
    ) -> Result<Value> {
        let bytes = serde_json::to_vec(body)?;
        let req = self
            .signed_request(auth, Method::POST, endpoint, Some(bytes))?
            .header("Accept", "application/json")
            .header("Origin", "https://polymarket.com")
            .header("Referer", "https://polymarket.com/");

        Ok(self.send_signed(req).await?.json().await?)
    }

    /// Create and post an order in one call
    pub async fn create_and_post_order(
        &self,
        order_args: &OrderArgs,
        options: &OrderOptions,
    ) -> Result<Value> {
        let order = self.create_order(order_args, 0, options).await?;
        self.post_order(order.order, OrderType::GTC).await
    }

    /// Cancel exactly one scope, returning confirmed IDs and per-ID failure reasons.
    /// Returns an error for empty selectors, authentication, HTTP or decoding failures.
    pub async fn cancel(&self, scope: CancelScope<'_>) -> Result<CancelResponse> {
        let (endpoint, body) = match scope {
            CancelScope::All => ("/cancel-all", None),
            CancelScope::Orders(ids)
                if !ids.is_empty() && ids.iter().all(|id| !id.trim().is_empty()) =>
            {
                ("/orders", Some(serde_json::to_vec(ids)?))
            },
            CancelScope::Order(id) if !id.trim().is_empty() => (
                "/order",
                Some(serde_json::to_vec(&serde_json::json!({"orderID":id}))?),
            ),
            CancelScope::Market(id) if !id.trim().is_empty() => (
                "/cancel-market-orders",
                Some(serde_json::to_vec(&serde_json::json!({"market":id}))?),
            ),
            CancelScope::Asset(id) if !id.trim().is_empty() => (
                "/cancel-market-orders",
                Some(serde_json::to_vec(&serde_json::json!({"asset_id":id}))?),
            ),
            _ => return Err(PolyfillError::validation("Empty cancellation selector")),
        };
        let req = self.signed_request(self.l2_auth()?, Method::DELETE, endpoint, body)?;
        Ok(self.send_signed(req).await?.json().await?)
    }

    async fn pages<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        filters: impl serde::Serialize,
        start: Option<&str>,
    ) -> Result<Vec<T>> {
        let auth = self.l2_auth()?;
        let mut cursor = start.unwrap_or("MA==").to_owned();
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        while cursor != "LTE=" {
            let req = self
                .signed_request(auth, Method::GET, endpoint, None)?
                .query(&filters)
                .query(&[("next_cursor", &cursor)]);
            if cursor.trim().is_empty() || !seen.insert(cursor) {
                return Err(PolyfillError::parse(
                    "Empty or repeated pagination cursor",
                    None,
                ));
            }
            let Object(page): Object<Page<T>> = self.send_signed(req).await?.json().await?;
            let data = page.data.into_iter().map(|Object(row)| row);
            if rows.is_empty() {
                rows = data.collect();
            } else {
                rows.extend(data);
            }
            cursor = page.next_cursor;
        }
        Ok(rows)
    }

    /// Get open orders with optional filtering
    ///
    /// This retrieves all open orders for the authenticated user. You can filter by:
    /// - Order ID (exact match)
    /// - Asset/Token ID (all orders for a specific token)
    /// - Market ID (all orders for a specific market)
    ///
    /// The response includes order status, fill information, and timestamps.
    pub async fn get_orders(
        &self,
        params: Option<&crate::types::OpenOrderParams>,
        next_cursor: Option<&str>,
    ) -> Result<Vec<crate::types::OpenOrder>> {
        self.pages(
            "/data/orders",
            params.map(|p| p.to_query_params()).unwrap_or_default(),
            next_cursor,
        )
        .await
    }

    /// Get trade history with optional filtering
    ///
    /// This retrieves historical trades for the authenticated user. You can filter by:
    /// - Trade ID (exact match)
    /// - Maker address (trades where you were the maker)
    /// - Market ID (trades in a specific market)
    /// - Asset/Token ID (trades for a specific token)
    /// - Time range (before/after timestamps)
    ///
    /// Trades are returned in reverse chronological order (newest first).
    pub async fn get_trades(
        &self,
        trade_params: Option<&crate::types::TradeParams>,
        next_cursor: Option<&str>,
    ) -> Result<Vec<Value>> {
        self.pages(
            "/data/trades",
            trade_params
                .map(|p| p.to_query_params())
                .unwrap_or_default(),
            next_cursor,
        )
        .await
    }

    /// Read cached balance and allowance for `asset`; fails on missing auth or HTTP errors.
    pub async fn get_balance_allowance(&self, asset: BalanceAsset) -> Result<Value> {
        let request = self.balance_request("/balance-allowance", asset)?;
        Ok(self.send_signed(request).await?.json().await?)
    }

    /// Refresh `asset` from chain; fails on missing auth or HTTP errors.
    pub async fn update_balance_allowance(&self, asset: BalanceAsset) -> Result<()> {
        let request = self.balance_request("/balance-allowance/update", asset)?;
        self.send_signed(request).await?;
        Ok(())
    }

    fn balance_request(&self, endpoint: &str, asset: BalanceAsset) -> Result<RequestBuilder> {
        let auth @ (builder, _) = self.l2_auth()?;
        let (asset_type, token_id) = match asset {
            BalanceAsset::Collateral => ("COLLATERAL", None),
            BalanceAsset::Ctf(id) => ("CONDITIONAL", Some(id)),
            BalanceAsset::V2(id) => ("CONDITIONAL-V2", Some(id)),
        };
        let mut request = self
            .signed_request(auth, Method::GET, endpoint, None)?
            .query(&[("asset_type", asset_type)]);
        if let Some(id) = token_id {
            request = request.query(&[("token_id", id.to_string())]);
        }
        Ok(request.query(&[("signature_type", builder.wallet().signature_type())]))
    }

    /// Set up notifications for order fills and other events
    ///
    /// This configures push notifications so you get alerted when:
    /// - Your orders get filled
    /// - Your orders get cancelled
    /// - Market conditions change significantly
    ///
    /// The signature proves you own the account and want to receive notifications.
    pub async fn get_notifications(&self) -> Result<Value> {
        let auth @ (builder, _) = self.l2_auth()?;
        let request = self
            .signed_request(auth, Method::GET, "/notifications", None)?
            .query(&[("signature_type", builder.wallet().signature_type())]);
        Ok(self.send_signed(request).await?.json().await?)
    }

    async fn token_batch<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        ids: &[String],
    ) -> Result<T> {
        let body: Vec<_> = ids
            .iter()
            .map(|token_id| TokenRequest { token_id })
            .collect();
        let req = self
            .http_client
            .post(format!("{}{endpoint}", self.base_url))
            .json(&body);
        Ok(send(req).await?.json().await?)
    }

    async fn token_values(
        &self,
        endpoint: &str,
        ids: &[String],
    ) -> Result<HashMap<String, Decimal>> {
        let mut values = HashMap::new();
        for chunk in ids.chunks(BATCH_LIMIT) {
            let batch: HashMap<String, Option<Decimal>> = self.token_batch(endpoint, chunk).await?;
            values.extend(
                batch
                    .into_iter()
                    .filter_map(|(id, value)| value.map(|v| (id, v))),
            );
        }
        Ok(values)
    }

    /// Return available midpoints by token ID. A failed batch returns an error.
    pub async fn get_midpoints(&self, token_ids: &[String]) -> Result<HashMap<String, Decimal>> {
        self.token_values("/midpoints", token_ids).await
    }

    /// Return available prices by token and side (BUY = best bid, SELL = best ask).
    /// Missing or null quotes are absent, not zero. A failed batch returns an error.
    pub async fn get_prices(
        &self,
        book_params: &[crate::types::BookParams],
    ) -> Result<HashMap<String, HashMap<Side, Decimal>>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "UPPERCASE", deny_unknown_fields)]
        struct Quotes {
            buy: Option<Decimal>,
            sell: Option<Decimal>,
        }

        let mut prices: HashMap<String, HashMap<Side, Decimal>> = HashMap::new();
        for chunk in book_params.chunks(BATCH_LIMIT) {
            let req = self
                .http_client
                .post(format!("{}/prices", self.base_url))
                .json(chunk);
            let batch: HashMap<String, Object<Quotes>> = send(req).await?.json().await?;
            prices.reserve(batch.len());
            for (id, Object(quotes)) in batch {
                if quotes.buy.is_none() && quotes.sell.is_none() {
                    continue;
                }
                let sides = prices.entry(id).or_default();
                if let Some(bid) = quotes.buy {
                    sides.insert(Side::BUY, bid);
                }
                if let Some(ask) = quotes.sell {
                    sides.insert(Side::SELL, ask);
                }
            }
        }
        Ok(prices)
    }

    /// Return available books keyed by asset ID, omitting missing tokens.
    /// A failed batch returns an error rather than an incomplete snapshot.
    pub async fn get_order_books(
        &self,
        token_ids: &[String],
    ) -> Result<HashMap<String, OrderBookSummary>> {
        let mut books = HashMap::new();
        for chunk in token_ids.chunks(BATCH_LIMIT) {
            let batch: Vec<OrderBookSummary> = self.token_batch("/books", chunk).await?;
            books.extend(batch.into_iter().map(|book| (book.asset_id.clone(), book)));
        }
        Ok(books)
    }

    /// Return the order identified by `order_id`, a single unreserved URL path segment.
    ///
    /// # Errors
    ///
    /// Returns a validation error for empty IDs, `.` or `..`, or characters outside
    /// ASCII letters, digits and `-._~`. A mismatched response ID is a parse error.
    /// Authentication, request and decoding errors propagate.
    pub async fn get_order(&self, order_id: &str) -> Result<crate::types::OpenOrder> {
        // URL parsing normalizes dot segments before the request path is signed.
        if matches!(order_id, "" | "." | "..")
            || !order_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        {
            return Err(PolyfillError::validation("Invalid order ID path segment"));
        }
        let endpoint = format!("/data/order/{order_id}");
        let req = self.signed_request(self.l2_config()?, Method::GET, &endpoint, None)?;
        let Object(order): Object<crate::types::OpenOrder> =
            self.send_signed(req).await?.json().await?;
        if order.id != order_id {
            return Err(PolyfillError::parse(
                "Mismatched order ID in response",
                None,
            ));
        }
        Ok(order)
    }

    /// Get last trade price for a token
    pub async fn get_last_trade_price(&self, token_id: &str) -> Result<Value> {
        let response = send(
            self.http_client
                .get(format!("{}/last-trade-price", self.base_url))
                .query(&[("token_id", token_id)]),
        )
        .await?;

        response
            .json::<Value>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    /// Return available last trades by token ID. Missing IDs in returned rows are errors.
    pub async fn get_last_trade_prices(
        &self,
        token_ids: &[String],
    ) -> Result<HashMap<String, Value>> {
        let mut prices = HashMap::new();
        for chunk in token_ids.chunks(BATCH_LIMIT) {
            let batch: Vec<Value> = self.token_batch("/last-trades-prices", chunk).await?;
            for trade in batch {
                let id = trade["token_id"]
                    .as_str()
                    .ok_or_else(|| PolyfillError::parse("Missing last trade token_id", None))?;
                prices.insert(id.to_owned(), trade);
            }
        }
        Ok(prices)
    }

    /// Drop (delete) notifications by IDs
    pub async fn drop_notifications(&self, ids: &[String]) -> Result<Value> {
        let req = self
            .signed_request(self.l2_config()?, Method::DELETE, "/notifications", None)?
            .query(&[("ids", ids.join(","))]);
        Ok(self.send_signed(req).await?.json().await?)
    }

    /// Check if an order is scoring
    pub async fn is_order_scoring(&self, order_id: &str) -> Result<bool> {
        let req = self
            .signed_request(self.l2_config()?, Method::GET, "/order-scoring", None)?
            .query(&[("order_id", order_id)]);
        let result: Value = self.send_signed(req).await?.json().await?;

        Ok(result["scoring"].as_bool().unwrap_or(false))
    }

    /// Check if multiple orders are scoring
    pub async fn are_orders_scoring(
        &self,
        order_ids: &[&str],
    ) -> Result<std::collections::HashMap<String, bool>> {
        let auth = self.l2_config()?;
        let body = serde_json::to_vec(order_ids)?;
        let req = self.signed_request(auth, Method::POST, "/orders-scoring", Some(body))?;
        Ok(self.send_signed(req).await?.json().await?)
    }

    /// Get sampling markets with pagination
    pub async fn get_sampling_markets(
        &self,
        next_cursor: Option<&str>,
    ) -> Result<crate::types::MarketsResponse> {
        let next_cursor = next_cursor.unwrap_or("MA=="); // INITIAL_CURSOR

        let response = send(
            self.http_client
                .get(format!("{}/sampling-markets", self.base_url))
                .query(&[("next_cursor", next_cursor)]),
        )
        .await?;

        response
            .json::<crate::types::MarketsResponse>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    /// Get sampling simplified markets with pagination
    pub async fn get_sampling_simplified_markets(
        &self,
        next_cursor: Option<&str>,
    ) -> Result<crate::types::SimplifiedMarketsResponse> {
        let next_cursor = next_cursor.unwrap_or("MA=="); // INITIAL_CURSOR

        let response = send(
            self.http_client
                .get(format!("{}/sampling-simplified-markets", self.base_url))
                .query(&[("next_cursor", next_cursor)]),
        )
        .await?;

        response
            .json::<crate::types::SimplifiedMarketsResponse>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    /// Get markets with pagination
    pub async fn get_markets(
        &self,
        next_cursor: Option<&str>,
    ) -> Result<crate::types::MarketsResponse> {
        let next_cursor = next_cursor.unwrap_or("MA=="); // INITIAL_CURSOR

        let response = send(
            self.http_client
                .get(format!("{}/markets", self.base_url))
                .query(&[("next_cursor", next_cursor)]),
        )
        .await?;

        response
            .json::<crate::types::MarketsResponse>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    /// Get simplified markets with pagination
    pub async fn get_simplified_markets(
        &self,
        next_cursor: Option<&str>,
    ) -> Result<crate::types::SimplifiedMarketsResponse> {
        let next_cursor = next_cursor.unwrap_or("MA=="); // INITIAL_CURSOR

        let response = send(
            self.http_client
                .get(format!("{}/simplified-markets", self.base_url))
                .query(&[("next_cursor", next_cursor)]),
        )
        .await?;

        response
            .json::<crate::types::SimplifiedMarketsResponse>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    /// Get single market by condition ID
    pub async fn get_market(&self, condition_id: &str) -> Result<crate::types::Market> {
        let response = send(
            self.http_client
                .get(format!("{}/markets/{}", self.base_url, condition_id)),
        )
        .await?;

        response
            .json::<crate::types::Market>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    /// Get market trades events
    pub async fn get_market_trades_events(&self, condition_id: &str) -> Result<Value> {
        let response = send(self.http_client.get(format!(
            "{}/live-activity/events/{}",
            self.base_url, condition_id
        )))
        .await?;

        response
            .json::<Value>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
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

async fn decode_api_credentials(response: reqwest::Response) -> Result<ApiCreds> {
    let body = response.bytes().await?;
    // Serde errors can quote credential values, so discard the entire decode error.
    serde_json::from_slice::<Object<ApiCreds>>(&body)
        .map(|Object(creds)| creds)
        .map_err(|_| PolyfillError::parse("Invalid API credential response", None))
}

fn is_existing_api_key(body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Rejection {
        code: Option<String>,
        error: Option<String>,
        message: Option<String>,
    }

    let Ok(Object(rejection)) = serde_json::from_slice::<Object<Rejection>>(body) else {
        return false;
    };
    if let Some(code) = rejection.code.as_deref() {
        return matches!(code, "API_KEY_ALREADY_EXISTS" | "DUPLICATE_API_KEY");
    }
    rejection.error.or(rejection.message).is_some_and(|reason| {
        reason.eq_ignore_ascii_case("API key already exists")
            || reason.eq_ignore_ascii_case("duplicate API key")
    })
}

#[cfg(test)]
mod tests {
    use super::{ClobClient, OrderArgs as ClientOrderArgs};
    use crate::types::{ClobMarketDetails, OrderOptions, Side};
    use crate::{ApiCredentials, CancelResponse, CancelScope, PolyfillError};
    use mockito::{Matcher, Server};
    use rust_decimal::Decimal;
    use serde::Deserialize;
    use serde_json::json;
    use std::str::FromStr;
    use tokio;

    fn reconciliation_client(url: &str) -> ClobClient {
        let mut client = create_test_client_with_auth(url);
        client.set_api_creds(ApiCredentials {
            api_key: "fixture".into(),
            secret: "dGVzdA==".into(),
            passphrase: "fixture".into(),
        });
        client
    }

    #[tokio::test]
    async fn orders_continue_after_empty_page_and_default_missing_trades() {
        let mut server = Server::new_async().await;
        let order = json!({"id":"first", "status":"LIVE", "market":"m", "original_size":"5",
            "outcome":"Yes", "maker_address":"maker", "owner":"owner", "price":"0.45",
            "side":"BUY", "size_matched":"0", "asset_id":"t", "expiration":"0", "created_at":"1"});
        let mut last = order.clone();
        last["id"] = json!("last");
        last["associate_trades"] = json!(null);
        let mut mocks = Vec::new();
        for (cursor, next, data) in [
            ("MA==", "a", vec![order]),
            ("a", "b", vec![]),
            ("b", "LTE=", vec![last]),
        ] {
            mocks.push(
                server
                    .mock("GET", "/data/orders")
                    .match_query(Matcher::UrlEncoded("next_cursor".into(), cursor.into()))
                    .with_body(json!({"next_cursor":next,"data":data}).to_string())
                    .create_async()
                    .await,
            );
        }
        let client = reconciliation_client(&server.url());
        let orders = client.get_orders(None, None).await.unwrap();
        assert_eq!(
            orders.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            ["first", "last"]
        );
        assert!(orders.iter().all(|o| o.associate_trades.is_empty()));
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn trades_flatten_pages_and_keep_time_bounds() {
        let mut server = Server::new_async().await;
        let mut mocks = Vec::new();
        for (cursor, next, data) in [
            ("start", "a", json!([{"id":1},{"id":2}])),
            ("a", "b", json!([])),
            ("b", "LTE=", json!([{"id":3}])),
        ] {
            mocks.push(
                server
                    .mock("GET", "/data/trades")
                    .match_query(Matcher::AllOf(vec![
                        Matcher::UrlEncoded("next_cursor".into(), cursor.into()),
                        Matcher::UrlEncoded("before".into(), "20".into()),
                        Matcher::UrlEncoded("after".into(), "10".into()),
                    ]))
                    .with_body(json!({"next_cursor":next,"data":data}).to_string())
                    .create_async()
                    .await,
            );
        }
        let filters = crate::TradeParams {
            id: None,
            maker_address: None,
            market: None,
            asset_id: None,
            before: Some(20),
            after: Some(10),
        };
        let rows = reconciliation_client(&server.url())
            .get_trades(Some(&filters), Some("start"))
            .await
            .unwrap();
        assert_eq!(rows, [json!({"id":1}), json!({"id":2}), json!({"id":3})]);
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn malformed_authenticated_pages_are_parse_errors() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        for (cursor, body) in [
            ("positional", r#"[[],"LTE="]"#),
            ("missing", r#"{"data":[]}"#),
            (
                "duplicate",
                r#"{"data":[],"next_cursor":"a","next_cursor":"LTE="}"#,
            ),
        ] {
            let orders = server
                .mock("GET", "/data/orders")
                .match_query(Matcher::UrlEncoded("next_cursor".into(), cursor.into()))
                .with_body(body)
                .create_async()
                .await;
            let trades = server
                .mock("GET", "/data/trades")
                .match_query(Matcher::UrlEncoded("next_cursor".into(), cursor.into()))
                .with_body(body)
                .create_async()
                .await;
            assert!(matches!(
                client.get_orders(None, Some(cursor)).await,
                Err(PolyfillError::Parse { .. })
            ));
            assert!(matches!(
                client.get_trades(None, Some(cursor)).await,
                Err(PolyfillError::Parse { .. })
            ));
            orders.assert_async().await;
            trades.assert_async().await;
        }
    }

    #[tokio::test]
    async fn malformed_trade_on_later_page_invalidates_history() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        for (start, row) in [
            ("null", json!(null)),
            ("number", json!(42)),
            ("array", json!(["invalid"])),
        ] {
            let cursor = format!("next-{start}");
            let first = server
                .mock("GET", "/data/trades")
                .match_query(Matcher::UrlEncoded("next_cursor".into(), start.into()))
                .with_body(json!({"data":[{"id":"first"}],"next_cursor":cursor}).to_string())
                .create_async()
                .await;
            let next = server
                .mock("GET", "/data/trades")
                .match_query(Matcher::UrlEncoded("next_cursor".into(), cursor))
                .with_body(json!({"data":[row],"next_cursor":"LTE="}).to_string())
                .create_async()
                .await;
            assert!(matches!(
                client.get_trades(None, Some(start)).await,
                Err(PolyfillError::Parse { .. })
            ));
            first.assert_async().await;
            next.assert_async().await;
        }
    }

    #[tokio::test]
    async fn positional_orders_are_rejected_in_pages_and_individual_reads() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let row = json!([
            [],
            "id",
            "LIVE",
            "m",
            "5",
            "Yes",
            "maker",
            "owner",
            "0.45",
            "BUY",
            "0",
            "t",
            "0",
            "GTC",
            "1"
        ]);
        let page = server
            .mock("GET", "/data/orders?next_cursor=start")
            .with_body(json!({"data":[row],"next_cursor":"LTE="}).to_string())
            .create_async()
            .await;
        let order = server
            .mock("GET", "/data/order/id")
            .with_body(row.to_string())
            .create_async()
            .await;
        assert!(matches!(
            client.get_orders(None, Some("start")).await,
            Err(PolyfillError::Parse { .. })
        ));
        assert!(matches!(
            client.get_order("id").await,
            Err(PolyfillError::Parse { .. })
        ));
        page.assert_async().await;
        order.assert_async().await;
    }

    #[tokio::test]
    async fn cursor_cycle_fails_before_repeating_request() {
        let mut server = Server::new_async().await;
        let first = server
            .mock("GET", "/data/orders?next_cursor=a")
            .with_body(r#"{"next_cursor":"b","data":[]}"#)
            .create_async()
            .await;
        let second = server
            .mock("GET", "/data/orders?next_cursor=b")
            .with_body(r#"{"next_cursor":"a","data":[]}"#)
            .create_async()
            .await;
        let err = reconciliation_client(&server.url())
            .get_orders(None, Some("a"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("repeated pagination cursor"));
        first.assert_async().await;
        second.assert_async().await;
    }

    #[test]
    fn sparse_cancellation_requires_explicit_confirmation() {
        let success: CancelResponse = serde_json::from_str(r#"{"canceled":["a"]}"#).unwrap();
        assert!(success.is_canceled("a"));
        assert!(!success.is_canceled("missing"));

        let failure: CancelResponse =
            serde_json::from_str(r#"{"not_canceled":{"a":"matched"}}"#).unwrap();
        assert_eq!(failure.not_canceled["a"], "matched");
        assert!(!failure.is_canceled("a"));
        assert!(!failure.is_canceled("missing"));

        for body in [r#"{}"#, r#"{"success":true}"#, r#"{"canceled":null}"#] {
            assert!(serde_json::from_str::<CancelResponse>(body).is_err());
        }
    }

    #[tokio::test]
    async fn cancellation_requires_explicit_scope_and_reports_partial_outcomes() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let bad_ids = ["a".to_string(), " ".to_string()];
        for scope in [
            CancelScope::Market(""),
            CancelScope::Asset(" "),
            CancelScope::Order(""),
            CancelScope::Orders(&[]),
            CancelScope::Orders(&bad_ids),
        ] {
            assert!(client
                .cancel(scope)
                .await
                .unwrap_err()
                .to_string()
                .contains("Empty cancellation selector"));
        }
        let ids = ["a".to_string(), "b".to_string()];
        for (scope, path, body) in [
            (CancelScope::Order("a"), "/order", r#"{"orderID":"a"}"#),
            (CancelScope::Orders(&ids), "/orders", r#"["a","b"]"#),
            (
                CancelScope::Market("m"),
                "/cancel-market-orders",
                r#"{"market":"m"}"#,
            ),
            (
                CancelScope::Asset("t"),
                "/cancel-market-orders",
                r#"{"asset_id":"t"}"#,
            ),
            (CancelScope::All, "/cancel-all", ""),
        ] {
            let mock = server
                .mock("DELETE", path)
                .match_body(body)
                .with_body(r#"{"canceled":["a"],"not_canceled":{"b":"already matched"}}"#)
                .create_async()
                .await;
            let result = client.cancel(scope).await.unwrap();
            assert!(result.is_canceled("a"));
            assert!(!result.is_canceled("b"));
            assert!(!result.is_canceled("unknown"));
            assert_eq!(result.not_canceled["b"], "already matched");
            mock.assert_async().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn custom_requests_on_shared_transport_expose_redirects() {
        let mut server = Server::new_async().await;
        let redirect = server
            .mock("GET", "/probe")
            .with_status(302)
            .with_header("location", "/destination")
            .create_async()
            .await;
        let client = ClobClient::new(&server.url());
        let response = client
            .http_client()
            .get(format!("{}/probe", server.url()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        redirect.assert_async().await;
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
    async fn signature_covers_encoded_prefix_without_trailing_slashes_or_query() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&format!("{}/gateway v1///", server.url()));
        let request = client
            .balance_request("/balance-allowance", crate::BalanceAsset::Collateral)
            .unwrap();
        let built = request.try_clone().unwrap().build().unwrap();
        let timestamp = built.headers()["poly_timestamp"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let path = "/gateway%20v1/balance-allowance";
        let signature =
            crate::auth::build_hmac_signature("dGVzdA==", timestamp, "GET", path, None).unwrap();
        let mock = server
            .mock("GET", path)
            .match_query("asset_type=COLLATERAL&signature_type=0")
            .match_header("poly_signature", signature.as_str())
            .with_status(403)
            .with_body(format!("invalid signature: {signature}"))
            .create_async()
            .await;
        let error = client.send_signed(request).await.unwrap_err();
        assert!(!format!("{error:?} {error}").contains(&signature));
        assert!(matches!(error, PolyfillError::Api { status: 403, .. }));
        mock.assert_async().await;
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
        assert_eq!(error.retry_delay(), Some(std::time::Duration::from_secs(7)));
        let rendered = format!("{error:?} {error}");
        for secret in ["fixture", "dGVzdA=="] {
            assert!(!rendered.contains(secret));
        }
        assert!(matches!(
            error,
            PolyfillError::Api { status: 503, message, .. } if message.contains("cancel-only")
        ));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn signed_rejections_discard_embedded_proofs_and_escaped_credentials() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let proof = format!("0x{}", "ab".repeat(65));
        for body in [
            r#"{"order":{"signature":"order-proof-sentinel"}}"#,
            r#"{"error":"invalid order: {\"signature\":\"order-proof-sentinel\"}"}"#,
            r#"{"error":"invalid order: {\"sign\\u0061ture\":\"order-proof-sentinel\"}"}"#,
            r#"{"headers":{"poly_passphrase":"fixt\u0075re"}}"#,
            &proof,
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
            assert_eq!(error.retry_delay(), Some(std::time::Duration::MAX));
            let rendered = format!("{error:?} {error}");
            for secret in ["order-proof-sentinel", "fixture", "fixt", &proof] {
                assert!(!rendered.contains(secret));
            }
            assert!(matches!(
                error,
                PolyfillError::Api { status: 429, message, .. }
                    if message == super::SIGNED_REJECTION
            ));
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn get_order_rejects_unsafe_segments_before_authentication() {
        let server = Server::new_async().await;
        let client = create_test_client_with_auth(&server.url());
        for id in [
            "",
            ".",
            "..",
            "../../balance-allowance/update?asset_type=COLLATERAL&signature_type=0",
            "a/b",
            "a\\b",
            "a?b",
            "a#b",
            "%2e%2E",
            "a%2Fb",
            "%41",
            "a\nb",
            "a\0b",
            "a b",
            "a:b",
            "é",
        ] {
            assert!(
                matches!(
                    client.get_order(id).await,
                    Err(PolyfillError::Validation { .. })
                ),
                "expected validation error for {id:?}"
            );
        }
    }

    #[tokio::test]
    async fn get_order_preserves_hash_and_unreserved_fixture_paths() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        for id in [
            "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "fixture-1_..~Az",
        ] {
            let path = format!("/data/order/{id}");
            let order = json!({
                "id": id, "status": "LIVE", "market": "m", "original_size": "5",
                "outcome": "Yes", "maker_address": "maker", "owner": "owner", "price": "0.45",
                "side": "BUY", "size_matched": "0", "asset_id": "t", "expiration": "0",
                "created_at": "1"
            });
            let mock = server
                .mock("GET", path.as_str())
                .with_body(order.to_string())
                .create_async()
                .await;
            assert_eq!(client.get_order(id).await.unwrap().id, id);
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn get_order_rejects_another_orders_response_without_echoing_it() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let body = json!({
            "id": "order-B", "status": "LIVE", "market": "m", "original_size": "5",
            "outcome": "Yes", "maker_address": "maker", "owner": "private-owner", "price": "0.45",
            "side": "BUY", "size_matched": "0", "asset_id": "t", "expiration": "0",
            "created_at": "1"
        })
        .to_string();
        let mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/data/order/order-[AB]$".into()),
            )
            .with_body(body)
            .expect(2)
            .create_async()
            .await;

        let error = client.get_order("order-A").await.unwrap_err();
        assert!(matches!(error, PolyfillError::Parse { .. }));
        let message = format!("{error:?} {error}");
        assert!(!message.contains("order-B"));
        assert!(!message.contains("private-owner"));
        assert_eq!(client.get_order("order-B").await.unwrap().id, "order-B");
        mock.assert_async().await;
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
            assert_eq!(
                err.retry_delay(),
                seconds.map(std::time::Duration::from_secs)
            );
            assert!(
                matches!(err, PolyfillError::Api { status: actual, message, .. } if actual == status as u16 && message == reason)
            );
            mock.assert_async().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn split_prices_preserve_zero_missing_and_both_sides() {
        let mut server = Server::new_async().await;
        let mut params: Vec<_> = (0..500)
            .map(|i| crate::BookParams {
                token_id: i.to_string(),
                side: Side::BUY,
            })
            .collect();
        params.push(crate::BookParams {
            token_id: "0".into(),
            side: Side::SELL,
        });
        let first = server
            .mock("POST", "/prices")
            .match_body(Matcher::Json(json!(&params[..500])))
            .with_body(r#"{"499":{"BUY":"0","SELL":null},"0":{"BUY":"0.41"},"2":{"BUY":null}}"#)
            .create_async()
            .await;
        let last = server
            .mock("POST", "/prices")
            .match_body(Matcher::Json(json!([{"token_id":"0","side":"SELL"}])))
            .with_body(r#"{"0":{"BUY":null,"SELL":"0.44"}}"#)
            .create_async()
            .await;
        let prices = create_test_client(&server.url())
            .get_prices(&params)
            .await
            .unwrap();
        assert_eq!(prices["0"][&Side::BUY], Decimal::new(41, 2));
        assert_eq!(prices["0"][&Side::SELL], Decimal::new(44, 2));
        assert_eq!(prices["499"][&Side::BUY], Decimal::ZERO);
        assert!(!prices["499"].contains_key(&Side::SELL));
        assert!(!prices.contains_key("1"));
        assert!(!prices.contains_key("2"));
        first.assert_async().await;
        last.assert_async().await;
    }

    #[tokio::test]
    async fn positional_quotes_and_incomplete_books_are_parse_errors() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let prices = server
            .mock("POST", "/prices")
            .with_body(r#"{"123":["0.49","0.50"]}"#)
            .create_async()
            .await;
        let books = server
            .mock("POST", "/books")
            .with_body(r#"[{"asset_id":"123","bids":[],"asks":[]}]"#)
            .create_async()
            .await;
        let params = [crate::BookParams {
            token_id: "123".into(),
            side: Side::BUY,
        }];
        assert!(matches!(
            client.get_prices(&params).await,
            Err(PolyfillError::Parse { .. })
        ));
        assert!(matches!(
            client.get_order_books(&["123".into()]).await,
            Err(PolyfillError::Parse { .. })
        ));
        prices.assert_async().await;
        books.assert_async().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn split_books_and_last_trades_are_keyed_not_positional() {
        let mut server = Server::new_async().await;
        let ids: Vec<_> = (0..501).map(|i| i.to_string()).collect();
        let requests: Vec<_> = ids.iter().map(|id| json!({"token_id":id})).collect();
        let book = |id: &str| {
            json!({"market":"m","asset_id":id,"hash":id,"timestamp":"1",
            "bids":[],"asks":[],"min_order_size":"1","tick_size":"0.01","neg_risk":false})
        };
        let mut mocks = Vec::new();
        for (path, first, last) in [
            (
                "/books",
                json!([book("499"), book("0")]),
                json!([book("500")]),
            ),
            (
                "/last-trades-prices",
                json!([{"token_id":"499","price":"0"},{"token_id":"0","price":"0.3"}]),
                json!([{"token_id":"500","price":"1"}]),
            ),
            (
                "/midpoints",
                json!({"499":"0","1":null}),
                json!({"500":"1"}),
            ),
            ("/spreads", json!({"499":"0"}), json!({"500":"1"})),
        ] {
            for (request, response) in [(&requests[..500], first), (&requests[500..], last)] {
                mocks.push(
                    server
                        .mock("POST", path)
                        .match_body(Matcher::Json(json!(request)))
                        .with_body(response.to_string())
                        .create_async()
                        .await,
                );
            }
        }
        let client = create_test_client(&server.url());
        let books = client.get_order_books(&ids).await.unwrap();
        assert_eq!(books["499"].hash, "499");
        assert_eq!(books["0"].hash, "0");
        assert_eq!(books["500"].hash, "500");
        assert!(!books.contains_key("1"));
        let trades = client.get_last_trade_prices(&ids).await.unwrap();
        assert_eq!(trades["499"]["price"], "0");
        assert_eq!(trades["500"]["price"], "1");
        assert!(!trades.contains_key("1"));
        for values in [
            client.get_midpoints(&ids).await.unwrap(),
            client.get_spreads(&ids).await.unwrap(),
        ] {
            assert_eq!(values["499"], Decimal::ZERO);
            assert_eq!(values["500"], Decimal::ONE);
            assert!(!values.contains_key("1"));
        }
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    fn create_test_client(base_url: &str) -> ClobClient {
        ClobClient::new(base_url)
    }

    fn create_test_client_with_auth(base_url: &str) -> ClobClient {
        ClobClient::with_l1_headers(
            base_url,
            "0x1234567890123456789012345678901234567890123456789012345678901234",
            137,
            crate::Wallet::Eoa,
        )
        .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn current_thread_client_can_request_server_time() {
        let mut server = Server::new_async().await;
        let time = server
            .mock("GET", "/time")
            .with_body("1700000000")
            .create_async()
            .await;

        let client = ClobClient::new(&server.url());
        assert_eq!(client.get_server_time().await.unwrap(), 1_700_000_000);
        time.assert_async().await;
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
        assert_eq!(client.chain_id, 137);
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
            137,
            crate::Wallet::Eoa,
            api_creds,
        )
        .unwrap();

        assert_eq!(client.base_url, "https://test.example.com");
        assert!(client.signer().is_some());
        assert!(client.api_creds.is_some());
        assert_eq!(client.chain_id, 137);
    }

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
    async fn test_get_sampling_markets_success() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "limit": "10",
            "count": "2", 
            "next_cursor": null,
            "data": [
                {
                    "condition_id": "0x123",
                    "tokens": [
                        {"token_id": "0x456", "outcome": "Yes"},
                        {"token_id": "0x789", "outcome": "No"}
                    ],
                    "rewards": {
                        "rates": null,
                        "min_size": "1.0",
                        "max_spread": "0.1",
                        "event_start_date": null,
                        "event_end_date": null,
                        "in_game_multiplier": null,
                        "reward_epoch": null
                    },
                    "min_incentive_size": null,
                    "max_incentive_spread": null,
                    "active": true,
                    "closed": false,
                    "question_id": "0x123",
                    "minimum_order_size": "1.0",
                    "minimum_tick_size": "0.01",
                    "description": "Test market",
                    "category": "test",
                    "end_date_iso": null,
                    "game_start_time": null,
                    "question": "Will this test pass?",
                    "market_slug": "test-market",
                    "seconds_delay": "0",
                    "icon": "",
                    "fpmm": ""
                }
            ]
        }"#;

        let mock = server
            .mock("GET", "/sampling-markets")
            .match_query(Matcher::UrlEncoded("next_cursor".into(), "MA==".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_sampling_markets(None).await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let markets = result.unwrap();
        assert_eq!(markets.data.len(), 1);
        assert_eq!(markets.data[0].question, "Will this test pass?");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_sampling_markets_with_cursor() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "limit": "5",
            "count": "0",
            "next_cursor": null,
            "data": []
        }"#;

        let mock = server
            .mock("GET", "/sampling-markets")
            .match_query(Matcher::AllOf(vec![Matcher::UrlEncoded(
                "next_cursor".into(),
                "test_cursor".into(),
            )]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_sampling_markets(Some("test_cursor")).await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let markets = result.unwrap();
        assert_eq!(markets.data.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_order_book_success() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "market": "0x123",
            "asset_id": "0x123",
            "hash": "0xabc123",
            "timestamp": "1234567890",
            "bids": [
                {"price": "0.75", "size": "100.0"}
            ],
            "asks": [
                {"price": "0.76", "size": "50.0"}
            ],
            "min_order_size": "5",
            "tick_size": "0.01",
            "neg_risk": false
        }"#;

        let mock = server
            .mock("GET", "/book")
            .match_query(Matcher::UrlEncoded("token_id".into(), "0x123".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_order_book("0x123").await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let book = result.unwrap();
        assert_eq!(book.market, "0x123");
        assert_eq!(book.bids.len(), 1);
        assert_eq!(book.asks.len(), 1);
        assert_eq!(book.min_order_size, Decimal::from_str("5").unwrap());
        assert_eq!(book.tick_size, Decimal::from_str("0.01").unwrap());
        assert!(!book.neg_risk);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_midpoint_success() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "mid": "0.755"
        }"#;

        let mock = server
            .mock("GET", "/midpoint")
            .match_query(Matcher::UrlEncoded("token_id".into(), "0x123".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_midpoint("0x123").await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.mid, Decimal::from_str("0.755").unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_spread_success() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "spread": "0.01"
        }"#;

        let mock = server
            .mock("GET", "/spread")
            .match_query(Matcher::UrlEncoded("token_id".into(), "0x123".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_spread("0x123").await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.spread, Decimal::from_str("0.01").unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_price_success() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "price": "0.76"
        }"#;

        let mock = server
            .mock("GET", "/price")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("token_id".into(), "0x123".into()),
                Matcher::UrlEncoded("side".into(), "BUY".into()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_price("0x123", Side::BUY).await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let response = result.unwrap();
        assert_eq!(response.price, Decimal::from_str("0.76").unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_tick_size_success() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "minimum_tick_size": "0.01"
        }"#;

        let mock = server
            .mock("GET", "/tick-size")
            .match_query(Matcher::UrlEncoded("token_id".into(), "0x123".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_tick_size("0x123").await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let tick_size = result.unwrap();
        assert_eq!(tick_size, Decimal::from_str("0.01").unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_clob_market_info_success() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/clob-markets/0xcondition")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(include_str!(
                "../tests/fixtures/clob_market_info_fee_enabled.json"
            ))
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_clob_market_info("0xcondition").await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let market = result.unwrap();
        assert_eq!(market.condition_id, "0xcondition");
        assert_eq!(market.tokens.len(), 2);
        assert_eq!(market.tokens[0].token_id, "0xyes");
        assert_eq!(market.tokens[0].outcome, "Yes");
        assert_eq!(market.tokens[1].token_id, "0xno");
        assert_eq!(market.tokens[1].outcome, "No");
        assert_eq!(market.minimum_order_size, Decimal::from_str("5.0").unwrap());
        assert_eq!(market.minimum_tick_size, Decimal::new(1, 3));
        assert_eq!(market.version.as_deref(), Some("v2"));
        assert!(market.is_taker_order_delay_enabled);
        assert_eq!(market.neg_risk, None);
        assert_eq!(market.game_start_time, None);
        assert_eq!(market.is_blockaid_check_enabled, None);
        assert_eq!(market.minimum_order_age_seconds, None);
        assert_eq!(market.rfq_enabled, None);
        let schedule = market.fee_details.unwrap();
        assert_eq!(schedule.fee_rate, Decimal::new(5, 2));
        assert_eq!(schedule.fee_exponent, 1);
        assert!(schedule.taker_only);
        for (role, expected) in [
            (crate::FeeRole::Taker, Decimal::new(125, 2)),
            (crate::FeeRole::Maker, Decimal::ZERO),
        ] {
            let fee = crate::calculate_fee(Decimal::from(100), Decimal::new(5, 1), &schedule, role);
            assert_eq!(fee.unwrap(), expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_clob_market_info_fee_free_success() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/clob-markets/0xcondition-free")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(include_str!(
                "../tests/fixtures/clob_market_info_fee_free.json"
            ))
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_clob_market_info("0xcondition-free").await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let market = result.unwrap();
        assert_eq!(market.condition_id, "0xcondition-free");
        let encoded = serde_json::to_value(&market).unwrap();
        assert!(encoded.get("nr").is_none());
        assert!(encoded.get("v").is_none());
        assert_eq!(market.tokens.len(), 2);
        assert_eq!(market.tokens[0].token_id, "0xfreeyes");
        assert_eq!(market.tokens[0].outcome, "Yes");
        assert_eq!(market.tokens[1].token_id, "0xfreeno");
        assert_eq!(market.tokens[1].outcome, "No");
        assert_eq!(market.minimum_order_size, Decimal::from_str("5.0").unwrap());
        assert_eq!(
            market.minimum_tick_size,
            Decimal::from_str("0.001").unwrap()
        );
        let schedule = market.fee_details.unwrap();
        assert_eq!(schedule.fee_rate, Decimal::ZERO);
        assert_eq!(schedule.fee_exponent, 0);
        assert!(!schedule.taker_only);
        assert_eq!(market.game_start_time, None);
        assert_eq!(market.neg_risk, None);
        assert_eq!(market.rfq_enabled, Some(false));
        assert_eq!(market.is_blockaid_check_enabled, Some(true));
        assert_eq!(market.minimum_order_age_seconds, Some(0));
    }

    #[test]
    fn test_clob_market_info_missing_and_malformed_schedules() {
        let mut body: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/clob_market_info_fee_enabled.json"
        ))
        .unwrap();
        body.as_object_mut().unwrap().remove("fd");
        let market = ClobMarketDetails::deserialize(&body).unwrap();
        assert_eq!(market.fee_details, None);
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!([0.05, 1, true]),
            serde_json::json!({"r": "invalid", "e": 1, "to": true}),
            serde_json::json!({"r": -0.05, "e": 1, "to": true}),
            serde_json::json!({"r": 0.05, "e": 1.5, "to": true}),
            serde_json::json!({"e": 1, "to": true}),
            serde_json::json!({"r": 0.05, "e": 1}),
        ] {
            body["fd"] = invalid;
            assert!(ClobMarketDetails::deserialize(&body).is_err());
        }
    }

    #[test]
    fn test_clob_market_info_scientific_rate_requires_exact_result() {
        let fixture = include_str!("../tests/fixtures/clob_market_info_fee_enabled.json");
        let body = fixture.replace("0.05", "5e-2");
        let market: ClobMarketDetails = serde_json::from_str(&body).unwrap();
        assert_eq!(market.fee_details.unwrap().fee_rate, Decimal::new(5, 2));

        let body = fixture.replace("0.05", "0.00000000000000000000000000001e27");
        let market: ClobMarketDetails = serde_json::from_str(&body).unwrap();
        assert_eq!(market.fee_details.unwrap().fee_rate, Decimal::new(1, 2));

        let body = fixture.replace("0.05", "1e-29");
        assert!(serde_json::from_str::<ClobMarketDetails>(&body).is_err());
    }

    #[test]
    fn test_clob_market_info_exact_decimal_rate() {
        let body = include_str!("../tests/fixtures/clob_market_info_fee_enabled.json")
            .replace("0.05", "0.05000000000000000001");
        let market: ClobMarketDetails = serde_json::from_str(&body).unwrap();
        let encoded = serde_json::to_string(&market).unwrap();
        let decoded: ClobMarketDetails = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            decoded.fee_details.unwrap().fee_rate,
            Decimal::from_str("0.05000000000000000001").unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn market_buy_walks_best_asks_with_cash_minimum() {
        let mut server = Server::new_async().await;
        let book = server
            .mock("GET", "/book")
            .match_query(Matcher::UrlEncoded("token_id".into(), "123".into()))
            .with_body(
                r#"{
                "market":"condition","asset_id":"123","hash":"abc","timestamp":"1234567890",
                "bids":[],"asks":[{"price":"0.54","size":"30"},{"price":"0.52","size":"25"}],
                "version":"v2",
                "min_order_size":"5","tick_size":"0.01","neg_risk":false
            }"#,
            )
            .create_async()
            .await;
        let client = create_test_client_with_auth(&server.url());
        let args = crate::MarketOrderArgs {
            token_id: "123".into(),
            amount: Decimal::new(101, 2),
            max_price: Decimal::new(52001, 5),
        };
        let mut options = OrderOptions::new(crate::OrderProtocol::V2);
        assert!(client.create_market_order(&args, &options).await.is_err());
        options.minimum_market_buy_cash = Some(Decimal::ONE);
        let signed = client.create_market_order(&args, &options).await.unwrap();
        assert_eq!(signed.order.maker_amount(), "1010000");
        assert_eq!(signed.order.taker_amount(), "1942300");
        book.assert_async().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn market_buy_requires_matching_book_and_fresh_price_within_cap() {
        use crate::OrderProtocol::{Ctf, V2};

        let args = crate::MarketOrderArgs {
            token_id: "123".into(),
            amount: Decimal::ONE,
            max_price: Decimal::new(50, 2),
        };
        for (version, protocol, asset, risk, ask, accepted) in [
            (None, Ctf, "123", false, "0.50", true),
            (None, V2, "123", false, "0.50", false),
            (Some(json!("v2")), Ctf, "123", false, "0.50", false),
            (Some(json!("v3")), V2, "123", false, "0.50", false),
            (Some(json!(null)), Ctf, "123", false, "0.50", false),
            (Some(json!("v2")), V2, "456", false, "0.50", false),
            (Some(json!("v2")), V2, "123", true, "0.50", false),
            (Some(json!("v2")), V2, "123", false, "0.51", false),
        ] {
            let mut body = json!({
                "market":"condition","asset_id":asset,"hash":"abc","timestamp":"1234567890",
                "bids":[],"asks":[{"price":ask,"size":"30"}],
                "min_order_size":"5","tick_size":"0.01","neg_risk":risk
            });
            if let Some(version) = version {
                body["version"] = version;
            }
            let mut server = Server::new_async().await;
            let client = create_test_client_with_auth(&server.url());
            let book = server
                .mock("GET", "/book")
                .match_query(Matcher::UrlEncoded("token_id".into(), "123".into()))
                .with_body(body.to_string())
                .create_async()
                .await;
            let mut options = OrderOptions::new(protocol);
            options.minimum_market_buy_cash = Some(Decimal::ONE);
            options.neg_risk = Some(false);
            let result = client.create_market_order(&args, &options).await;
            assert_eq!(result.is_ok(), accepted, "{body}: {result:?}");
            book.assert_async().await;
        }
    }

    #[tokio::test]
    async fn single_and_batch_posts_preserve_validated_order_fields() {
        use crate::types::{OrderProtocol, OrderType, PostOrderArgs};

        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let options = OrderOptions {
            tick_size: Some(Decimal::new(1, 2)),
            minimum_order_size: Some(Decimal::from(5)),
            ..OrderOptions::new(OrderProtocol::V2)
        };
        let args = ClientOrderArgs::new("123", Decimal::new(5, 1), Decimal::from(5), Side::SELL);
        let mut order = client.create_order(&args, 0, &options).await.unwrap().order;
        let expected = json!({
            "order": order, "owner": "fixture", "orderType": "GTC",
            "postOnly": true, "deferExec": false
        });
        // GTC must clear a stale GTD deadline before serializing either request.
        order.expiration = "123".into();
        let single = server
            .mock("POST", "/order")
            .match_body(Matcher::Json(expected.clone()))
            .with_body(r#"{"orderID":"a"}"#)
            .create_async()
            .await;
        let batch = server
            .mock("POST", "/orders")
            .match_body(Matcher::Json(json!([expected])))
            .with_body(r#"[{"orderID":"b"}]"#)
            .create_async()
            .await;
        let response = client
            .post_order_with_options(order.clone(), OrderType::GTC, true)
            .await
            .unwrap();
        assert_eq!(response["orderID"], "a");
        let entries = [PostOrderArgs::new(order, OrderType::GTC, true)];
        assert_eq!(
            client.post_orders(&entries).await.unwrap()[0]["orderID"],
            "b"
        );
        single.assert_async().await;
        batch.assert_async().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_single_and_mixed_batch_never_post() {
        use crate::types::{OrderProtocol, OrderType, PostOrderArgs};

        let mut server = Server::new_async().await;
        let single = server.mock("POST", "/order").expect(0).create_async().await;
        let batch = server
            .mock("POST", "/orders")
            .expect(0)
            .create_async()
            .await;
        let mut client = create_test_client_with_auth(&server.url());
        client.set_api_creds(ApiCredentials::default());
        let options = OrderOptions {
            tick_size: Some(Decimal::new(1, 2)),
            minimum_order_size: Some(Decimal::from(5)),
            ..OrderOptions::new(OrderProtocol::V2)
        };
        let args = ClientOrderArgs::new("123", Decimal::new(5, 1), Decimal::from(5), Side::SELL);
        let order = client.create_order(&args, 0, &options).await.unwrap().order;
        for (kind, post_only) in [
            (OrderType::GTD, false),
            (OrderType::FAK, true),
            (OrderType::FOK, true),
        ] {
            assert!(matches!(
                client
                    .post_order_with_options(order.clone(), kind, post_only)
                    .await,
                Err(PolyfillError::Validation { .. })
            ));
            let entries = [
                PostOrderArgs::new(order.clone(), OrderType::GTC, true),
                PostOrderArgs::new(order.clone(), kind, post_only),
            ];
            assert!(matches!(
                client.post_orders(&entries).await,
                Err(PolyfillError::Validation { .. })
            ));
        }
        assert!(matches!(
            client.post_order(order, OrderType::GTD).await,
            Err(PolyfillError::Validation { .. })
        ));
        single.assert_async().await;
        batch.assert_async().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_create_order_missing_tick_uses_clob_market_info() {
        let mut server = Server::new_async().await;
        let markets_by_token_mock = server
            .mock("GET", "/markets-by-token/123")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"condition_id": "0xcondition"}"#)
            .create_async()
            .await;
        let mut metadata: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/clob_market_info_fee_enabled.json"
        ))
        .unwrap();
        metadata["v"] = "v1".into();
        metadata["nr"] = false.into();
        metadata["t"][0]["t"] = "123".into();
        let clob_market_mock = server
            .mock("GET", "/clob-markets/0xcondition")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(metadata.to_string())
            .create_async()
            .await;
        let tick_size_mock = server
            .mock("GET", "/tick-size")
            .expect(0)
            .create_async()
            .await;

        let client = create_test_client_with_auth(&server.url());
        let order_args = ClientOrderArgs::new(
            "123",
            Decimal::from_str("0.75").unwrap(),
            Decimal::from_str("10").unwrap(),
            Side::BUY,
        );
        let options = OrderOptions::new(crate::types::OrderProtocol::Ctf);
        let result = client.create_order(&order_args, 0, &options).await;

        markets_by_token_mock.assert_async().await;
        clob_market_mock.assert_async().await;
        tick_size_mock.assert_async().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn supplied_tick_still_resolves_minimum_and_validates_protocol() {
        let args = ClientOrderArgs::new("123", Decimal::new(5, 1), Decimal::from(5), Side::BUY);
        let options = OrderOptions {
            tick_size: Some(Decimal::new(1, 3)),
            ..OrderOptions::new(crate::OrderProtocol::V2)
        };
        for version in ["v2", "v1"] {
            let mut server = Server::new_async().await;
            let client = create_test_client_with_auth(&server.url());
            let by_token = server
                .mock("GET", "/markets-by-token/123")
                .with_body(r#"{"condition_id":"0xcondition"}"#)
                .create_async()
                .await;
            // Includes a fractional fd.r and omits gst. Both versions are otherwise signable.
            let mut market: serde_json::Value = serde_json::from_str(include_str!(
                "../tests/fixtures/clob_market_info_fee_enabled.json"
            ))
            .unwrap();
            market["t"][0]["t"] = json!("123");
            market["v"] = json!(version);
            market["nr"] = json!(false);
            let details = server
                .mock("GET", "/clob-markets/0xcondition")
                .with_body(market.to_string())
                .create_async()
                .await;
            let result = client.create_order(&args, 0, &options).await;
            if version == "v2" {
                assert_eq!(result.unwrap().order.taker_amount(), "5000000");
            } else {
                assert!(matches!(result, Err(PolyfillError::Validation { .. })));
            }
            by_token.assert_async().await;
            details.assert_async().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_neg_risk_success() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "neg_risk": false
        }"#;

        let mock = server
            .mock("GET", "/neg-risk")
            .match_query(Matcher::UrlEncoded("token_id".into(), "0x123".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_neg_risk("0x123").await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let neg_risk = result.unwrap();
        assert!(!neg_risk);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_api_error_handling() {
        let mut server = Server::new_async().await;

        let mock = server
            .mock("GET", "/book")
            .match_query(Matcher::UrlEncoded(
                "token_id".into(),
                "invalid_token".into(),
            ))
            .with_status(404)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error": "Market not found"}"#)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_order_book("invalid_token").await;

        mock.assert_async().await;
        assert!(result.is_err());

        let error = result.unwrap_err();
        // The error should be either Network or Api error
        assert!(
            matches!(error, PolyfillError::Network { .. })
                || matches!(error, PolyfillError::Api { .. })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_network_error_handling() {
        // Test with invalid URL to simulate network error
        let client = create_test_client("http://invalid-host-that-does-not-exist.com");
        let result = client.get_order_book("0x123").await;

        assert!(result.is_err());
        let error = result.unwrap_err();
        assert!(matches!(error, PolyfillError::Network { .. }));
    }

    #[test]
    fn test_client_url_validation() {
        let client = create_test_client("https://test.example.com");
        assert_eq!(client.base_url, "https://test.example.com");

        let client2 = create_test_client("http://localhost:8080");
        assert_eq!(client2.base_url, "http://localhost:8080");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_midpoints_batch() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "0x123": "0.755",
            "0x456": "0.623"
        }"#;

        let mock = server
            .mock("POST", "/midpoints")
            .with_header("content-type", "application/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let token_ids = vec!["0x123".to_string(), "0x456".to_string()];
        let result = client.get_midpoints(&token_ids).await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let midpoints = result.unwrap();
        assert_eq!(midpoints.len(), 2);
        assert_eq!(
            midpoints.get("0x123").unwrap(),
            &Decimal::from_str("0.755").unwrap()
        );
        assert_eq!(
            midpoints.get("0x456").unwrap(),
            &Decimal::from_str("0.623").unwrap()
        );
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
        assert_eq!(auth_client.chain_id, 137);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_ok() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{"status": "ok"}"#;

        let mock = server
            .mock("GET", "/ok")
            .with_header("content-type", "application/json")
            .with_status(200)
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_ok().await;

        mock.assert_async().await;
        assert!(result);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_prices_batch() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "0x123": {
                "BUY": "0.755",
                "SELL": "0.745"
            },
            "0x456": {
                "BUY": "0.623",
                "SELL": "0.613"
            }
        }"#;

        let mock = server
            .mock("POST", "/prices")
            .with_header("content-type", "application/json")
            .with_status(200)
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let book_params = vec![
            crate::types::BookParams {
                token_id: "0x123".to_string(),
                side: Side::BUY,
            },
            crate::types::BookParams {
                token_id: "0x456".to_string(),
                side: Side::SELL,
            },
        ];
        let result = client.get_prices(&book_params).await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let prices = result.unwrap();
        assert_eq!(prices.len(), 2);
        assert!(prices.contains_key("0x123"));
        assert!(prices.contains_key("0x456"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_server_time() {
        let mut server = Server::new_async().await;
        let mock_response = "1234567890"; // Plain text response

        let mock = server
            .mock("GET", "/time")
            .with_status(200)
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let result = client.get_server_time().await;

        mock.assert_async().await;
        assert!(result.is_ok());
        let timestamp = result.unwrap();
        assert_eq!(timestamp, 1234567890);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wallet_balance_reads_and_refreshes_use_the_same_identity() {
        use crate::{BalanceAsset, Wallet};
        use alloy_primitives::{Address, U256};
        let mut server = Server::new_async().await;
        let smart = Address::from([17; 20]);
        let key = alloy_primitives::hex::encode_prefixed([42; 32]);
        let owner = key
            .parse::<alloy_signer_local::PrivateKeySigner>()
            .unwrap()
            .address();
        let owner_header = alloy_primitives::hex::encode_prefixed(owner.as_slice());
        for (code, wallet) in [
            (0, Wallet::Eoa),
            (1, Wallet::Proxy(smart)),
            (2, Wallet::Safe(smart)),
            (3, Wallet::Deposit(smart)),
        ] {
            let client = ClobClient::with_l2_headers(
                &server.url(),
                &key,
                137,
                wallet,
                ApiCredentials {
                    api_key: "fixture".into(),
                    secret: "c3ludGhldGlj".into(),
                    passphrase: "fixture".into(),
                },
            )
            .unwrap();
            for (asset, query) in [
                (BalanceAsset::Collateral, "asset_type=COLLATERAL"),
                (
                    BalanceAsset::Ctf(U256::from(123)),
                    "asset_type=CONDITIONAL&token_id=123",
                ),
                (
                    BalanceAsset::V2(U256::from(1) << 128),
                    "asset_type=CONDITIONAL-V2&token_id=340282366920938463463374607431768211456",
                ),
            ] {
                let query = format!("{query}&signature_type={code}");
                let read = server
                    .mock("GET", "/balance-allowance")
                    .match_header("poly_address", owner_header.as_str())
                    .match_query(query.as_str())
                    .with_body(r#"{"balance":"7"}"#)
                    .create_async()
                    .await;
                let refresh = server
                    .mock("GET", "/balance-allowance/update")
                    .match_header("poly_address", owner_header.as_str())
                    .match_query(query.as_str())
                    .with_status(204)
                    .create_async()
                    .await;
                assert_eq!(
                    client.get_balance_allowance(asset).await.unwrap()["balance"],
                    "7"
                );
                client.update_balance_allowance(asset).await.unwrap();
                read.assert_async().await;
                refresh.assert_async().await;
            }
        }
    }

    #[tokio::test]
    async fn balance_endpoints_reject_redirects_and_preserve_retry_metadata() {
        use crate::BalanceAsset::Collateral;

        for status in [302, 503] {
            let mut server = Server::new_async().await;
            let client = reconciliation_client(&server.url());
            let redirected = server
                .mock("GET", "/redirect")
                .expect(0)
                .create_async()
                .await;
            for path in ["/balance-allowance", "/balance-allowance/update"] {
                let mut mock = server
                    .mock("GET", path)
                    .match_query("asset_type=COLLATERAL&signature_type=0")
                    .with_status(status)
                    .with_body(r#"{"balance":"7"}"#);
                mock = if status == 302 {
                    mock.with_header("location", "/redirect")
                } else {
                    mock.with_header("retry-after", "7")
                };
                let mock = mock.create_async().await;
                let error = if path == "/balance-allowance" {
                    client.get_balance_allowance(Collateral).await.unwrap_err()
                } else {
                    client
                        .update_balance_allowance(Collateral)
                        .await
                        .unwrap_err()
                };
                assert_eq!(error.is_retryable(), status == 503);
                assert_eq!(
                    error.retry_delay(),
                    (status == 503).then_some(std::time::Duration::from_secs(7))
                );
                assert!(matches!(
                    error,
                    PolyfillError::Api { status: actual, .. } if usize::from(actual) == status
                ));
                mock.assert_async().await;
            }
            redirected.assert_async().await;
        }
    }

    #[tokio::test]
    async fn user_subscription_requires_l2_and_redacts_credentials() {
        let mut client = create_test_client_with_auth("https://example.invalid");
        assert!(client.create_wss_auth().is_err());
        client.set_api_creds(ApiCredentials {
            api_key: "fixture-key".into(),
            secret: "dGVzdA==".into(),
            passphrase: "fixture-passphrase".into(),
        });
        let subscription = crate::types::WssSubscription {
            auth: client.create_wss_auth().unwrap(),
            markets: Some(vec!["condition".into()]),
            asset_ids: None,
            channel_type: "USER".into(),
        };
        let payload = serde_json::to_value(&subscription).unwrap();
        assert_eq!(payload["type"], "USER");
        assert_eq!(
            payload["auth"],
            json!({"apiKey":"fixture-key","secret":"dGVzdA==","passphrase":"fixture-passphrase"})
        );
        let debug = format!("{subscription:?}");
        for credential in ["fixture-key", "dGVzdA==", "fixture-passphrase"] {
            assert!(!debug.contains(credential));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn credentials_reuse_nonce_until_explicit_rotation() {
        let mut server = Server::new_async().await;
        let mut client = create_test_client_with_auth(&server.url());
        for (nonce, status, body) in [
            ("0", 400, r#"{"error":"API key already exists"}"#),
            ("41", 409, r#"{"code":"API_KEY_ALREADY_EXISTS"}"#),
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
            assert_eq!(error.retry_delay(), Some(std::time::Duration::from_secs(5)));
            assert!(matches!(
                error,
                PolyfillError::Api { status: 401, message, .. } if message == expected
            ));
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn credential_errors_only_retain_valid_retry_hints() {
        let mut server = Server::new_async().await;
        let client = create_test_client_with_auth(&server.url());
        let date = "Wed, 01 Jan 2025 00:00:07 GMT";
        for (hint, expected) in [
            ("passphrase-sentinel", None),
            ("18446744073709551616-sentinel", None),
            ("+7", None),
            ("Wednesday, 01-Jan-31T00:00:00 GMT", None),
            (date, Some(date)),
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
                PolyfillError::Api { status: 429, retry_after, .. }
                    if retry_after.as_deref() == expected
            ));
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn positional_credentials_are_not_accepted_as_a_key_set() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("POST", "/auth/api-key")
            .with_body(r#"["fixture-key","dGVzdA==","fixture-passphrase"]"#)
            .create_async()
            .await;
        let error = create_test_client_with_auth(&server.url())
            .create_or_derive_api_key()
            .await
            .unwrap_err();
        assert!(matches!(error, PolyfillError::Parse { .. }));
        assert!(!format!("{error:?}").contains("fixture"));
        mock.assert_async().await;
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
    async fn escaped_duplicate_code_derives_once_and_redacts_credential_errors() {
        let mut server = Server::new_async().await;
        let create = server
            .mock("POST", "/auth/api-key")
            .with_status(409)
            .with_body(r#"{"code":"DUPLICATE\u005fAPI_KEY","message":"already \"exists\""}"#)
            .create_async()
            .await;
        let derive = server
            .mock("GET", "/auth/derive-api-key")
            .with_status(503)
            .with_header("retry-after", "3")
            .with_body("sensitive")
            .create_async()
            .await;
        let client = create_test_client_with_auth(&server.url());
        let err = client.create_or_derive_api_key().await.unwrap_err();
        assert_eq!(err.retry_delay(), Some(std::time::Duration::from_secs(3)));
        assert!(matches!(
            err,
            PolyfillError::Api { status: 503, message, .. } if !message.contains("sensitive")
        ));
        create.assert_async().await;
        derive.assert_async().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_or_derive_api_key_preserves_non_duplicate_failures() {
        for (status, body) in [
            (400, r#"{"error":"invalid signature: sensitive"}"#),
            (409, r#"{"code":"INVALID_NONCE","message":"sensitive"}"#),
            (400, r#"{"error":"could not create api key"}"#),
            (400, r#"["API_KEY_ALREADY_EXISTS",null,null]"#),
            (409, "API key already exists: sensitive"),
            (503, r#"{"error":"API key already exists"}"#),
        ] {
            let mut server = Server::new_async().await;
            let create = server
                .mock("POST", "/auth/api-key")
                .with_status(status)
                .with_body(body)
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
                    error_code: None,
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
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_order_books_batch() {
        let mut server = Server::new_async().await;
        let mock_response = r#"[
            {
                "market": "0x123",
                "asset_id": "0x123",
                "hash": "test-hash",
                "timestamp": "1234567890",
                "bids": [{"price": "0.75", "size": "100.0"}],
                "asks": [{"price": "0.76", "size": "50.0"}],
                "min_order_size": "5",
                "tick_size": "0.01",
                "neg_risk": false
            }
        ]"#;

        let mock = server
            .mock("POST", "/books")
            .with_header("content-type", "application/json")
            .with_status(200)
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client(&server.url());
        let token_ids = vec!["0x123".to_string()];
        let result = client.get_order_books(&token_ids).await;

        mock.assert_async().await;
        if let Err(e) = &result {
            println!("Error: {:?}", e);
        }
        assert!(result.is_ok());
        let books = result.unwrap();
        assert_eq!(books.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_order_args_creation() {
        // Test OrderArgs creation and default values
        let order_args = ClientOrderArgs::new(
            "0x123",
            Decimal::from_str("0.75").unwrap(),
            Decimal::from_str("100.0").unwrap(),
            Side::BUY,
        );

        assert_eq!(order_args.token_id, "0x123");
        assert_eq!(order_args.price, Decimal::from_str("0.75").unwrap());
        assert_eq!(order_args.size, Decimal::from_str("100.0").unwrap());
        assert_eq!(order_args.side, Side::BUY);

        // Test default
        let default_args = ClientOrderArgs::default();
        assert_eq!(default_args.token_id, "");
        assert_eq!(default_args.price, Decimal::ZERO);
        assert_eq!(default_args.size, Decimal::ZERO);
        assert_eq!(default_args.side, Side::BUY);
    }
}
