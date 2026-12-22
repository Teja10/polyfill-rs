//! Wallet identity, open orders, trades, balances and notifications.

use super::{ClobClient, FIRST_PAGE};
use crate::errors::{PolyfillError, Result};
use crate::orders::{COLLATERAL_PUSD, CONDITIONAL_TOKENS, EXCHANGE_V2};
use crate::types::{OpenOrder, OpenOrderParams, Route, Side, TradeParams};
use crate::{BalanceAsset, TradingApproval};
use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const LAST_PAGE: &str = "LTE=";

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    next_cursor: String,
}

impl ClobClient {
    /// Return the approvals the funding account needs to trade `side` on `route`.
    /// Fails without a wallet.
    pub fn trading_approval(&self, side: Side, route: Route) -> Result<TradingApproval> {
        Ok(self.order_builder()?.trading_approval(side, route))
    }

    /// Get the wallet address
    pub fn get_address(&self) -> Option<String> {
        use alloy_primitives::hex;
        self.signer()
            .map(|s| hex::encode_prefixed(s.address().as_slice()))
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

    /// Return the pUSD collateral token address on Polygon.
    pub fn get_collateral_address(&self) -> &'static str {
        COLLATERAL_PUSD
    }

    /// Return the conditional tokens contract address on Polygon.
    pub fn get_conditional_address(&self) -> &'static str {
        CONDITIONAL_TOKENS
    }

    /// Return the standard CTF exchange contract address on Polygon.
    pub fn get_exchange_address(&self) -> &'static str {
        EXCHANGE_V2
    }

    async fn pages<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        filters: impl Serialize,
        start: Option<&str>,
    ) -> Result<Vec<T>> {
        let mut cursor = start.unwrap_or(FIRST_PAGE).to_owned();
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        while cursor != LAST_PAGE {
            let req = self
                .signed_request(Method::GET, endpoint, None)?
                .query(&filters)
                .query(&[("next_cursor", &cursor)]);
            if cursor.trim().is_empty() || !seen.insert(cursor) {
                return Err(PolyfillError::parse(
                    "Empty or repeated pagination cursor",
                    None,
                ));
            }
            let page: Page<T> = self.signed_json(req).await?;
            rows.extend(page.data);
            cursor = page.next_cursor;
        }
        Ok(rows)
    }

    /// Get open orders with optional filtering
    ///
    /// This retrieves all open orders for the authenticated user. You can filter by:
    /// - Order ID (exact match)
    /// - Market ID (all orders for a specific market)
    /// - Asset/Token ID (all orders for a specific token). The exchange answers HTTP 400 unless
    ///   the market ID is set too.
    ///
    /// The response includes order status, fill information, and timestamps.
    pub async fn get_orders(
        &self,
        params: Option<&OpenOrderParams>,
        next_cursor: Option<&str>,
    ) -> Result<Vec<OpenOrder>> {
        self.pages(
            "/data/orders",
            params
                .map(OpenOrderParams::to_query_params)
                .unwrap_or_default(),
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
        trade_params: Option<&TradeParams>,
        next_cursor: Option<&str>,
    ) -> Result<Vec<Value>> {
        self.pages(
            "/data/trades",
            trade_params
                .map(TradeParams::to_query_params)
                .unwrap_or_default(),
            next_cursor,
        )
        .await
    }

    /// Read cached balance and allowance for `asset`; fails on missing auth or HTTP errors.
    pub async fn get_balance_allowance(&self, asset: BalanceAsset) -> Result<Value> {
        self.signed_json(self.balance_request("/balance-allowance", asset)?)
            .await
    }

    /// Refresh `asset` from chain; fails on missing auth or HTTP errors.
    pub async fn update_balance_allowance(&self, asset: BalanceAsset) -> Result<()> {
        let request = self.balance_request("/balance-allowance/update", asset)?;
        self.send_signed(request).await?;
        Ok(())
    }

    fn balance_request(&self, endpoint: &str, asset: BalanceAsset) -> Result<RequestBuilder> {
        let signature_type = self.order_builder()?.wallet().signature_type();
        let (asset_type, token_id) = match asset {
            BalanceAsset::Collateral => ("COLLATERAL", None),
            BalanceAsset::Ctf(id) => ("CONDITIONAL", Some(id)),
            BalanceAsset::V2(id) => ("CONDITIONAL-V2", Some(id)),
        };
        let mut request = self
            .signed_request(Method::GET, endpoint, None)?
            .query(&[("asset_type", asset_type)]);
        if let Some(id) = token_id {
            request = request.query(&[("token_id", id.to_string())]);
        }
        Ok(request.query(&[("signature_type", signature_type)]))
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
        let signature_type = self.order_builder()?.wallet().signature_type();
        let request = self
            .signed_request(Method::GET, "/notifications", None)?
            .query(&[("signature_type", signature_type)]);
        self.signed_json(request).await
    }

    /// Return the order identified by `order_id`, a single unreserved URL path segment.
    ///
    /// # Errors
    ///
    /// Returns a validation error for empty IDs, `.` or `..`, or characters outside
    /// ASCII letters, digits and `-._~`. Returns [`PolyfillError::Api`] with status 404 if the
    /// account has no such order. A mismatched response ID is a parse error.
    /// Authentication, request and decoding errors propagate.
    pub async fn get_order(&self, order_id: &str) -> Result<OpenOrder> {
        // URL parsing normalizes dot segments before the request path is signed.
        if matches!(order_id, "" | "." | "..")
            || !order_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        {
            return Err(PolyfillError::validation("Invalid order ID path segment"));
        }
        let endpoint = format!("/data/order/{order_id}");
        let request = self.signed_request(Method::GET, &endpoint, None)?;
        // The exchange answers 200 with `null` for an order it does not know.
        let order: Option<OpenOrder> = self.signed_json(request).await?;
        let order = order.ok_or_else(|| PolyfillError::api(404, "Order not found"))?;
        if order.id != order_id {
            return Err(PolyfillError::parse(
                "Mismatched order ID in response",
                None,
            ));
        }
        Ok(order)
    }

    /// Drop (delete) notifications by IDs
    pub async fn drop_notifications(&self, ids: &[String]) -> Result<Value> {
        let req = self
            .signed_request(Method::DELETE, "/notifications", None)?
            .query(&[("ids", ids.join(","))]);
        self.signed_json(req).await
    }

    /// Check if an order is scoring
    pub async fn is_order_scoring(&self, order_id: &str) -> Result<bool> {
        let req = self
            .signed_request(Method::GET, "/order-scoring", None)?
            .query(&[("order_id", order_id)]);
        let result: Value = self.signed_json(req).await?;

        Ok(result["scoring"].as_bool().unwrap_or(false))
    }

    /// Check if multiple orders are scoring
    pub async fn are_orders_scoring(&self, order_ids: &[&str]) -> Result<HashMap<String, bool>> {
        let body = serde_json::to_vec(order_ids)?;
        let req = self.signed_request(Method::POST, "/orders-scoring", Some(body))?;
        self.signed_json(req).await
    }
}

#[cfg(test)]
mod tests {
    use crate::client::tests::{create_test_client_with_auth, reconciliation_client};
    use crate::client::ClobClient;
    use crate::{ApiCredentials, PolyfillError};
    use mockito::{Matcher, Server};
    use serde_json::json;
    use std::time::Duration;

    fn open_order(id: &str) -> serde_json::Value {
        json!({
            "id": id, "status": "LIVE", "market": "m", "original_size": "5", "outcome": "Yes",
            "maker_address": "maker", "owner": "private-owner", "price": "0.45", "side": "BUY",
            "size_matched": "0", "asset_id": "t", "expiration": "0", "created_at": "1"
        })
    }

    #[tokio::test]
    async fn orders_continue_after_empty_page_and_default_missing_trades() {
        let mut server = Server::new_async().await;
        let mut last = open_order("last");
        last["associate_trades"] = json!(null);
        let mut mocks = Vec::new();
        for (cursor, next, data) in [
            ("MA==", "a", vec![open_order("first")]),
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
        assert!(matches!(
            error,
            PolyfillError::Api { status: 403, message, .. }
                if message == "invalid signature: [redacted]"
        ));
        mock.assert_async().await;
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
            let mock = server
                .mock("GET", path.as_str())
                .with_body(open_order(id).to_string())
                .create_async()
                .await;
            assert_eq!(client.get_order(id).await.unwrap().id, id);
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn unknown_orders_are_distinct_from_corrupt_replies() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        for (body, unknown) in [("null", true), ("{}", false), ("", false)] {
            let mock = server
                .mock("GET", "/data/order/a")
                .with_body(body)
                .create_async()
                .await;
            let error = client.get_order("a").await.unwrap_err();
            assert!(!error.is_retryable());
            match error {
                PolyfillError::Api { status: 404, .. } => assert!(unknown, "{body}"),
                PolyfillError::Parse { .. } => assert!(!unknown, "{body}"),
                other => panic!("{body}: {other:?}"),
            }
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn get_order_rejects_another_orders_response_without_echoing_it() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/data/order/order-[AB]$".into()),
            )
            .with_body(open_order("order-B").to_string())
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
                assert!(matches!(
                    error,
                    PolyfillError::Api { status: actual, retry_after, .. }
                        if usize::from(actual) == status
                            && retry_after == (status == 503).then_some(Duration::from_secs(7))
                ));
                mock.assert_async().await;
            }
            redirected.assert_async().await;
        }
    }
}
