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
use crate::types::{CancelResponse, CancelScope};
use crate::types::{
    OrderOptions, PostOrder, PostOrderArgs, SignedOrderRequest, SignedOrderWithHash, WssAuth,
};
use alloy_primitives::U256;
use alloy_signer_local::PrivateKeySigner;
use reqwest::header::HeaderName;
use reqwest::Client;
use reqwest::{Method, RequestBuilder};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

const BATCH_LIMIT: usize = 500;

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    next_cursor: String,
}

#[derive(serde::Serialize)]
struct TokenRequest<'a> {
    token_id: &'a str,
}

async fn send(request: RequestBuilder) -> Result<reqwest::Response> {
    let response = request.send().await?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    // Keep the HTTP status and server hint even if the error body is truncated.
    let message = response
        .text()
        .await
        .unwrap_or_else(|error| error.to_string());
    Err(PolyfillError::Api {
        status: status.as_u16(),
        message,
        error_code: None,
        retry_after,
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
    pub http_client: Client,
    pub base_url: String,
    chain_id: u64,
    signer: Option<PrivateKeySigner>,
    api_creds: Option<ApiCreds>,
    order_builder: Option<crate::orders::OrderBuilder>,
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
    /// Create a new client with optimized HTTP/2 settings (benchmarked 11.4% faster)
    /// Now includes DNS caching, connection management, and buffer pooling
    pub fn new(host: &str) -> Self {
        // Benchmarked optimal configuration: 512KB stream window
        // Results: 309.3ms vs 349ms baseline (11.4% improvement)
        let optimized_client = reqwest::ClientBuilder::new()
            .http2_adaptive_window(true)
            .http2_initial_stream_window_size(512 * 1024) // 512KB - empirically optimal
            .tcp_nodelay(true)
            .pool_max_idle_per_host(10)
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            // HTTP/2 keep-alive to maintain warm connections
            .http2_keep_alive_interval(std::time::Duration::from_secs(10))
            .http2_keep_alive_timeout(std::time::Duration::from_secs(5))
            .http2_keep_alive_while_idle(true)
            .build()
            .unwrap_or_else(|_| Client::new());

        // Initialize DNS cache and pre-warm it
        let dns_cache = tokio::runtime::Handle::try_current().ok().and_then(|_| {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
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

        // Pre-warm buffer pool with 3 buffers
        let pool_clone = buffer_pool.clone();
        if let Ok(_handle) = tokio::runtime::Handle::try_current() {
            tokio::spawn(async move {
                pool_clone.prewarm(3).await;
            });
        }

        Self {
            http_client: optimized_client,
            base_url: host.to_string(),
            chain_id: 137, // Default to Polygon
            signer: None,
            api_creds: None,
            order_builder: None,
            dns_cache,
            connection_manager,
            buffer_pool,
        }
    }

    /// Create a client optimized for co-located environments
    pub fn new_colocated(host: &str) -> Self {
        let http_client = create_colocated_client().unwrap_or_else(|_| Client::new());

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
            signer: None,
            api_creds: None,
            order_builder: None,
            dns_cache: None,
            connection_manager,
            buffer_pool,
        }
    }

    /// Create a client optimized for internet connections
    pub fn new_internet(host: &str) -> Self {
        let http_client = create_internet_client().unwrap_or_else(|_| Client::new());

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
            signer: None,
            api_creds: None,
            order_builder: None,
            dns_cache: None,
            connection_manager,
            buffer_pool,
        }
    }

    /// Create a client with L1 headers (for authentication)
    pub fn with_l1_headers(host: &str, private_key: &str, chain_id: u64) -> Self {
        let signer = private_key
            .parse::<PrivateKeySigner>()
            .expect("Invalid private key");

        let order_builder = crate::orders::OrderBuilder::new(signer.clone(), None, None);

        let http_client = create_optimized_client().unwrap_or_else(|_| Client::new());

        // Initialize infrastructure modules
        let dns_cache = None; // Skip DNS cache for simplicity in this constructor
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
            chain_id,
            signer: Some(signer),
            api_creds: None,
            order_builder: Some(order_builder),
            dns_cache,
            connection_manager,
            buffer_pool,
        }
    }

    /// Create a client with L2 headers (for API key authentication)
    pub fn with_l2_headers(
        host: &str,
        private_key: &str,
        chain_id: u64,
        api_creds: ApiCreds,
    ) -> Self {
        let signer = private_key
            .parse::<PrivateKeySigner>()
            .expect("Invalid private key");

        let order_builder = crate::orders::OrderBuilder::new(signer.clone(), None, None);

        let http_client = create_optimized_client().unwrap_or_else(|_| Client::new());

        // Initialize infrastructure modules
        let dns_cache = None; // Skip DNS cache for simplicity in this constructor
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
            chain_id,
            signer: Some(signer),
            api_creds: Some(api_creds),
            order_builder: Some(order_builder),
            dns_cache,
            connection_manager,
            buffer_pool,
        }
    }

    /// Set API credentials
    pub fn set_api_creds(&mut self, api_creds: ApiCreds) {
        self.api_creds = Some(api_creds);
    }

    /// Get API credentials (if set)
    pub fn get_api_creds(&self) -> Option<&ApiCreds> {
        self.api_creds.as_ref()
    }

    /// Set the funder (proxy wallet) address for order signing
    ///
    /// On Polymarket, users trade through proxy wallets. The EOA signs orders
    /// but the proxy wallet is the actual owner of the funds.
    ///
    /// # Arguments
    /// * `funder` - The proxy wallet address (hex string with 0x prefix)
    /// * `sig_type` - Signature type: 1 for PolyProxy, 2 for PolyGnosisSafe
    pub fn set_funder(&mut self, funder: &str, sig_type: u8) {
        if let Some(signer) = &self.signer {
            let funder_address: alloy_primitives::Address =
                funder.parse().expect("Invalid funder address");
            let sig_type = match sig_type {
                1 => Some(crate::orders::SigType::PolyProxy),
                2 => Some(crate::orders::SigType::PolyGnosisSafe),
                _ => Some(crate::orders::SigType::Eoa),
            };
            self.order_builder = Some(crate::orders::OrderBuilder::new(
                signer.clone(),
                sig_type,
                Some(funder_address),
            ));
        }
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
        self.signer
            .as_ref()
            .map(|s| hex::encode_prefixed(s.address().as_slice()))
    }

    /// Create WebSocket authentication for authenticated channels
    ///
    /// Returns `WssAuth` which can be used with `subscribe_market_channel` or `subscribe_user_channel`
    /// to receive authenticated WebSocket messages including trades.
    pub fn create_wss_auth(&self) -> Result<WssAuth> {
        use alloy_primitives::{hex::encode_prefixed, U256};
        use std::time::{SystemTime, UNIX_EPOCH};

        let signer = self.signer.as_ref().ok_or_else(|| {
            PolyfillError::auth("No signer configured. Use with_l1_headers or with_l2_headers.")
        })?;

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_secs();

        let nonce = U256::from(timestamp);
        let timestamp_str = timestamp.to_string();

        // Sign using the same EIP-712 auth message as REST API
        let signature = crate::auth::sign_clob_auth_message(signer, timestamp_str.clone(), nonce)?;
        let address = encode_prefixed(signer.address().as_slice());

        Ok(WssAuth {
            address,
            signature,
            timestamp,
            nonce: nonce.to_string(),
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

        let signer = self.signer.as_ref()?;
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

    /// Create a new API key
    pub async fn create_api_key(&self, nonce: Option<U256>) -> Result<ApiCreds> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;

        let headers = create_l1_headers(signer, nonce)?;
        let req =
            self.create_request_with_headers(Method::POST, "/auth/api-key", headers.into_iter());

        let response = send(req).await?;

        Ok(response.json::<ApiCreds>().await?)
    }

    /// Derive an existing API key
    pub async fn derive_api_key(&self, nonce: Option<U256>) -> Result<ApiCreds> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;

        let headers = create_l1_headers(signer, nonce)?;
        let req = self.create_request_with_headers(
            Method::GET,
            "/auth/derive-api-key",
            headers.into_iter(),
        );

        let response = send(req).await?;

        Ok(response.json::<ApiCreds>().await?)
    }

    /// Create or derive API key (try create first, fallback to derive)
    pub async fn create_or_derive_api_key(&self, nonce: Option<U256>) -> Result<ApiCreds> {
        match self.create_api_key(nonce).await {
            Ok(creds) => Ok(creds),
            Err(PolyfillError::Api { status: 400, .. }) => self.derive_api_key(nonce).await,
            Err(error) => Err(error),
        }
    }

    /// Get all API keys for the authenticated user
    pub async fn get_api_keys(&self) -> Result<Vec<String>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::config("Signer not configured"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::config("API credentials not configured"))?;

        let method = Method::GET;
        let endpoint = "/auth/api-keys";
        let response =
            send(self.signed_request((signer, api_creds), method, endpoint, None)?).await?;

        let api_keys_response: crate::types::ApiKeysResponse = response
            .json()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))?;

        Ok(api_keys_response.api_keys)
    }

    /// Delete the current API key
    pub async fn delete_api_key(&self) -> Result<String> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::config("Signer not configured"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::config("API credentials not configured"))?;

        let method = Method::DELETE;
        let endpoint = "/auth/api-key";
        let response =
            send(self.signed_request((signer, api_creds), method, endpoint, None)?).await?;

        response
            .text()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    fn signed_request(
        &self,
        (signer, creds): (&PrivateKeySigner, &ApiCreds),
        method: Method,
        endpoint: &str,
        body: Option<Vec<u8>>,
    ) -> Result<RequestBuilder> {
        let headers = create_l2_headers(signer, creds, method.as_str(), endpoint, body.as_deref())?;
        let req = self.create_request_with_headers(method, endpoint, headers.into_iter());
        Ok(match body {
            Some(bytes) => req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes),
            None => req,
        })
    }

    /// Helper to create request with headers
    fn create_request_with_headers(
        &self,
        method: Method,
        endpoint: &str,
        headers: impl Iterator<Item = (&'static str, String)>,
    ) -> RequestBuilder {
        let req = self
            .http_client
            .request(method, format!("{}{}", &self.base_url, endpoint));
        headers.fold(req, |r, (k, v)| r.header(HeaderName::from_static(k), v))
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
        options: Option<&OrderOptions>,
    ) -> Result<OrderOptions> {
        let (tick_size, neg_risk, builder) = match options {
            Some(o) => (o.tick_size, o.neg_risk, o.builder),
            None => (None, None, alloy_primitives::B256::ZERO),
        };

        let tick_size = match tick_size {
            Some(t) => t,
            None => {
                let response = send(
                    self.http_client
                        .get(format!("{}/markets-by-token/{}", self.base_url, token_id)),
                )
                .await?;

                let token_market: MarketByTokenResponse = response.json().await?;
                self.get_clob_market_info(&token_market.condition_id)
                    .await?
                    .minimum_tick_size
            },
        };
        let neg_risk = match neg_risk {
            Some(nr) => nr,
            None => self.get_neg_risk(token_id).await?,
        };

        Ok(OrderOptions {
            tick_size: Some(tick_size),
            neg_risk: Some(neg_risk),
            builder,
        })
    }

    /// Check if price is in valid range
    fn is_price_in_range(&self, price: Decimal, tick_size: Decimal) -> bool {
        let min_price = tick_size;
        let max_price = Decimal::ONE - tick_size;
        price >= min_price && price <= max_price
    }

    /// Create an order
    pub async fn create_order(
        &self,
        order_args: &OrderArgs,
        expiration: u64,
        options: Option<&OrderOptions>,
    ) -> Result<SignedOrderWithHash> {
        let order_builder = self
            .order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Order builder not initialized"))?;

        let create_order_options = self
            .get_filled_order_options(&order_args.token_id, options)
            .await?;

        if !self.is_price_in_range(
            order_args.price,
            create_order_options.tick_size.expect("Should be filled"),
        ) {
            return Err(PolyfillError::validation(
                "Price is not in range of tick_size",
            ));
        }

        order_builder.create_order(self.chain_id, order_args, expiration, &create_order_options)
    }

    /// Calculate market price from order book
    async fn calculate_market_price(
        &self,
        token_id: &str,
        side: Side,
        amount: Decimal,
    ) -> Result<Decimal> {
        let book = self.get_order_book(token_id).await?;
        let order_builder = self
            .order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Order builder not initialized"))?;

        // Convert OrderSummary to BookLevel
        let levels: Vec<crate::types::BookLevel> = match side {
            Side::BUY => book
                .asks
                .into_iter()
                .map(|s| crate::types::BookLevel {
                    price: s.price,
                    size: s.size,
                })
                .collect(),
            Side::SELL => book
                .bids
                .into_iter()
                .map(|s| crate::types::BookLevel {
                    price: s.price,
                    size: s.size,
                })
                .collect(),
        };

        order_builder.calculate_market_price(&levels, amount)
    }

    /// Create a market order
    pub async fn create_market_order(
        &self,
        order_args: &crate::types::MarketOrderArgs,
        options: Option<&OrderOptions>,
    ) -> Result<SignedOrderWithHash> {
        let order_builder = self
            .order_builder
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Order builder not initialized"))?;

        let create_order_options = self
            .get_filled_order_options(&order_args.token_id, options)
            .await?;

        let price = self
            .calculate_market_price(&order_args.token_id, Side::BUY, order_args.amount)
            .await?;

        if !self.is_price_in_range(
            price,
            create_order_options.tick_size.expect("Should be filled"),
        ) {
            return Err(PolyfillError::validation(
                "Price is not in range of tick_size",
            ));
        }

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
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;

        // Owner field must reference the credential principal identifier
        // to maintain consistency with the authentication context layer
        let body =
            PostOrder::with_post_only(order, api_creds.api_key.clone(), order_type, post_only);

        let body = serde_json::to_vec(&body)?;
        let req = self
            .signed_request((signer, api_creds), Method::POST, "/order", Some(body))?
            .header("Accept", "application/json")
            .header("Origin", "https://polymarket.com")
            .header("Referer", "https://polymarket.com/");

        let response = send(req).await?;

        Ok(response.json::<Value>().await?)
    }

    /// Post multiple signed orders in one request.
    ///
    /// This uses the CLOB batch endpoint (`POST /orders`) and returns
    /// the raw JSON payload so callers can inspect per-order outcomes.
    pub async fn post_orders(&self, args: &[PostOrderArgs]) -> Result<Value> {
        if args.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }

        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;

        let body: Vec<PostOrder> = args
            .iter()
            .map(|a| {
                PostOrder::with_post_only(
                    a.order.clone(),
                    api_creds.api_key.clone(),
                    a.order_type,
                    a.post_only,
                )
            })
            .collect();

        let body = serde_json::to_vec(&body)?;
        let req = self
            .signed_request((signer, api_creds), Method::POST, "/orders", Some(body))?
            .header("Accept", "application/json")
            .header("Origin", "https://polymarket.com")
            .header("Referer", "https://polymarket.com/");

        let response = send(req).await?;

        Ok(response.json::<Value>().await?)
    }

    /// Create and post an order in one call
    pub async fn create_and_post_order(&self, order_args: &OrderArgs) -> Result<Value> {
        let order = self.create_order(order_args, 0, None).await?;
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
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;
        let creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;
        let req = self.signed_request((signer, creds), Method::DELETE, endpoint, body)?;
        Ok(send(req).await?.json().await?)
    }

    async fn pages<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        filters: impl serde::Serialize,
        start: Option<&str>,
    ) -> Result<Vec<T>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;
        let creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;
        let mut cursor = start.unwrap_or("MA==").to_owned();
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        while cursor != "LTE=" {
            let req = self
                .signed_request((signer, creds), Method::GET, endpoint, None)?
                .query(&filters)
                .query(&[("next_cursor", &cursor)]);
            if cursor.trim().is_empty() || !seen.insert(cursor) {
                return Err(PolyfillError::parse(
                    "Empty or repeated pagination cursor",
                    None,
                ));
            }
            let page: Page<T> = send(req).await?.json().await?;
            if rows.is_empty() {
                rows = page.data;
            } else {
                rows.extend(page.data);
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

    /// Get balance and allowance information for all assets
    ///
    /// This returns the current balance and allowance for each asset in your account.
    /// Balance is how much you own, allowance is how much the exchange can spend on your behalf.
    ///
    /// You need both balance and allowance to place orders - the exchange needs permission
    /// to move your tokens when orders are filled.
    pub async fn get_balance_allowance(
        &self,
        params: Option<crate::types::BalanceAllowanceParams>,
    ) -> Result<Value> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;

        let mut params = params.unwrap_or_default();
        if params.signature_type.is_none() {
            params.set_signature_type(
                self.order_builder
                    .as_ref()
                    .expect("OrderBuilder not set")
                    .get_sig_type(),
            );
        }

        let query_params = params.to_query_params();

        let method = Method::GET;
        let endpoint = "/balance-allowance";
        let response = send(
            self.signed_request((signer, api_creds), method, endpoint, None)?
                .query(&query_params),
        )
        .await?;

        response
            .json::<Value>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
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
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("Signer not set"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("API credentials not set"))?;

        let method = Method::GET;
        let endpoint = "/notifications";
        let response = send(
            self.signed_request((signer, api_creds), method, endpoint, None)?
                .query(&[(
                    "signature_type",
                    &self
                        .order_builder
                        .as_ref()
                        .expect("OrderBuilder not set")
                        .get_sig_type()
                        .to_string(),
                )]),
        )
        .await?;

        response
            .json::<Value>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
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
            let batch: HashMap<String, Quotes> = send(req).await?.json().await?;
            prices.reserve(batch.len());
            for (id, quotes) in batch {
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

    /// Get single order by ID
    pub async fn get_order(&self, order_id: &str) -> Result<crate::types::OpenOrder> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::config("Signer not configured"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::config("API credentials not configured"))?;

        let method = Method::GET;
        let endpoint = &format!("/data/order/{}", order_id);
        let response =
            send(self.signed_request((signer, api_creds), method, endpoint, None)?).await?;

        response
            .json::<crate::types::OpenOrder>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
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
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::config("Signer not configured"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::config("API credentials not configured"))?;

        let method = Method::DELETE;
        let endpoint = "/notifications";
        let response = send(
            self.signed_request((signer, api_creds), method, endpoint, None)?
                .query(&[("ids", ids.join(","))]),
        )
        .await?;

        response
            .json::<Value>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    /// Update balance allowance
    pub async fn update_balance_allowance(
        &self,
        params: Option<crate::types::BalanceAllowanceParams>,
    ) -> Result<Value> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::config("Signer not configured"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::config("API credentials not configured"))?;

        let mut params = params.unwrap_or_default();
        if params.signature_type.is_none() {
            params.set_signature_type(
                self.order_builder
                    .as_ref()
                    .expect("OrderBuilder not set")
                    .get_sig_type(),
            );
        }

        let query_params = params.to_query_params();

        let method = Method::GET;
        let endpoint = "/balance-allowance/update";
        let response = send(
            self.signed_request((signer, api_creds), method, endpoint, None)?
                .query(&query_params),
        )
        .await?;

        response
            .json::<Value>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
    }

    /// Check if an order is scoring
    pub async fn is_order_scoring(&self, order_id: &str) -> Result<bool> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::config("Signer not configured"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::config("API credentials not configured"))?;

        let method = Method::GET;
        let endpoint = "/order-scoring";
        let response = send(
            self.signed_request((signer, api_creds), method, endpoint, None)?
                .query(&[("order_id", order_id)]),
        )
        .await?;

        let result: Value = response
            .json()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))?;

        Ok(result["scoring"].as_bool().unwrap_or(false))
    }

    /// Check if multiple orders are scoring
    pub async fn are_orders_scoring(
        &self,
        order_ids: &[&str],
    ) -> Result<std::collections::HashMap<String, bool>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| PolyfillError::config("Signer not configured"))?;
        let api_creds = self
            .api_creds
            .as_ref()
            .ok_or_else(|| PolyfillError::config("API credentials not configured"))?;

        let method = Method::POST;
        let endpoint = "/orders-scoring";
        let body = serde_json::to_vec(order_ids)?;
        let response =
            send(self.signed_request((signer, api_creds), method, endpoint, Some(body))?).await?;

        response
            .json::<std::collections::HashMap<String, bool>>()
            .await
            .map_err(|e| PolyfillError::parse(format!("Failed to parse response: {}", e), None))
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

// Compatibility types that need to stay in client.rs
#[derive(Debug, Default)]
pub struct CreateOrderOptions {
    pub tick_size: Option<Decimal>,
    pub neg_risk: Option<bool>,
}

// Re-export for compatibility
pub type PolyfillClient = ClobClient;

#[cfg(test)]
mod tests {
    use super::{ClobClient, OrderArgs as ClientOrderArgs};
    use crate::types::{ClobMarketDetails, OrderOptions, Side};
    use crate::{ApiCredentials, CancelResponse, CancelScope, PolyfillError};
    use mockito::{Matcher, Server};
    use rust_decimal::Decimal;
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
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_client_creation() {
        let client = create_test_client("https://test.example.com");
        assert_eq!(client.base_url, "https://test.example.com");
        assert!(client.signer.is_none());
        assert!(client.api_creds.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_client_with_l1_headers() {
        let client = create_test_client_with_auth("https://test.example.com");
        assert_eq!(client.base_url, "https://test.example.com");
        assert!(client.signer.is_some());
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
            api_creds.clone(),
        );

        assert_eq!(client.base_url, "https://test.example.com");
        assert!(client.signer.is_some());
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
        assert_eq!(market.minimum_tick_size, Decimal::from_str("0.01").unwrap());
        assert_eq!(market.fee_details.fee_rate, 25);
        assert_eq!(market.fee_details.fee_exponent, 2);
        assert!(!market.fee_details.taker_only);
        assert!(!market.is_taker_order_delay_enabled);
        assert!(!market.neg_risk);
        assert!(market.is_blockaid_check_enabled);
        assert_eq!(market.minimum_order_age_seconds, 0);
        assert!(market.rfq_enabled);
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
        assert_eq!(market.fee_details.fee_rate, 0);
        assert_eq!(market.fee_details.fee_exponent, 0);
        assert!(!market.fee_details.taker_only);
        assert_eq!(market.game_start_time, None);
        assert!(!market.neg_risk);
        assert!(!market.rfq_enabled);
    }

    #[test]
    fn test_clob_market_info_missing_required_field_fails() {
        let body = include_str!("../tests/fixtures/clob_market_info_fee_enabled.json")
            .replace(r#"  "gst": "2026-04-27T12:00:00Z","#, "");

        let result = serde_json::from_str::<ClobMarketDetails>(&body);

        assert!(result.is_err());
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
        let clob_market_mock = server
            .mock("GET", "/clob-markets/0xcondition")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(include_str!(
                "../tests/fixtures/clob_market_info_fee_enabled.json"
            ))
            .create_async()
            .await;
        let neg_risk_mock = server
            .mock("GET", "/neg-risk")
            .match_query(Matcher::UrlEncoded("token_id".into(), "123".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"neg_risk": false}"#)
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
        let options = OrderOptions {
            tick_size: None,
            neg_risk: None,
            builder: alloy_primitives::B256::ZERO,
        };
        let result = client.create_order(&order_args, 0, Some(&options)).await;

        markets_by_token_mock.assert_async().await;
        clob_market_mock.assert_async().await;
        neg_risk_mock.assert_async().await;
        tick_size_mock.assert_async().await;
        assert!(result.is_ok());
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
        assert!(client.signer.is_none());
        assert!(client.api_creds.is_none());

        // Test with auth
        let auth_client = create_test_client_with_auth("https://test.example.com");
        assert!(auth_client.signer.is_some());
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
    async fn test_create_or_derive_api_key() {
        let mut server = Server::new_async().await;
        let mock_response = r#"{
            "apiKey": "test-api-key-123",
            "secret": "test-secret-456",
            "passphrase": "test-passphrase"
        }"#;

        // Mock both create and derive endpoints since the method tries both
        let create_mock = server
            .mock("POST", "/auth/api-key")
            .with_header("content-type", "application/json")
            .with_status(200)
            .with_body(mock_response)
            .create_async()
            .await;

        let client = create_test_client_with_auth(&server.url());
        let result = client.create_or_derive_api_key(None).await;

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
