//! Public market data: books, quotes, trades and market metadata.

use super::{ClobClient, FIRST_PAGE};
use crate::errors::{PolyfillError, Result};
use crate::types::{
    BookParams, ClobMarketDetails, Market, MarketsResponse, MidpointResponse, NegRiskResponse,
    OrderBookSummary, PriceResponse, Side, SimplifiedMarketsResponse, SpreadResponse,
    TickSizeResponse,
};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

const BATCH_LIMIT: usize = 500;

#[derive(Serialize)]
struct TokenRequest<'a> {
    token_id: &'a str,
}

impl ClobClient {
    /// Test basic connectivity
    pub async fn get_ok(&self) -> bool {
        self.get("/ok", &[]).await.is_ok()
    }

    /// Get server time
    pub async fn get_server_time(&self) -> Result<u64> {
        self.get_json("/time", &[]).await
    }

    /// Get order book for a token
    pub async fn get_order_book(&self, token_id: &str) -> Result<OrderBookSummary> {
        self.get_json("/book", &[("token_id", token_id)]).await
    }

    /// Get midpoint for a token
    pub async fn get_midpoint(&self, token_id: &str) -> Result<MidpointResponse> {
        self.get_json("/midpoint", &[("token_id", token_id)]).await
    }

    /// Get spread for a token
    pub async fn get_spread(&self, token_id: &str) -> Result<SpreadResponse> {
        self.get_json("/spread", &[("token_id", token_id)]).await
    }

    /// Return available spreads by token ID. A failed batch returns an error.
    pub async fn get_spreads(&self, token_ids: &[String]) -> Result<HashMap<String, Decimal>> {
        self.token_values("/spreads", token_ids).await
    }

    /// Get the best bid (BUY) or ask (SELL) for a token.
    pub async fn get_price(&self, token_id: &str, side: Side) -> Result<PriceResponse> {
        let query = [("token_id", token_id), ("side", side.as_str())];
        self.get_json("/price", &query).await
    }

    /// Get tick size for a token
    pub async fn get_tick_size(&self, token_id: &str) -> Result<Decimal> {
        let response: TickSizeResponse = self
            .get_json("/tick-size", &[("token_id", token_id)])
            .await?;
        Ok(response.minimum_tick_size)
    }

    /// Get typed V2 CLOB market details by condition id
    pub async fn get_clob_market_info(&self, condition_id: &str) -> Result<ClobMarketDetails> {
        self.get_json(&format!("/clob-markets/{condition_id}"), &[])
            .await
    }

    /// Get neg risk for a token
    pub async fn get_neg_risk(&self, token_id: &str) -> Result<bool> {
        let response: NegRiskResponse = self
            .get_json("/neg-risk", &[("token_id", token_id)])
            .await?;
        Ok(response.neg_risk)
    }

    async fn token_batch<T: DeserializeOwned>(&self, endpoint: &str, ids: &[String]) -> Result<T> {
        let body: Vec<_> = ids
            .iter()
            .map(|token_id| TokenRequest { token_id })
            .collect();
        self.post_json(endpoint, &body).await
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
        book_params: &[BookParams],
    ) -> Result<HashMap<String, HashMap<Side, Decimal>>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "UPPERCASE", deny_unknown_fields)]
        struct Quotes {
            buy: Option<Decimal>,
            sell: Option<Decimal>,
        }

        let mut prices: HashMap<String, HashMap<Side, Decimal>> = HashMap::new();
        for chunk in book_params.chunks(BATCH_LIMIT) {
            let batch: HashMap<String, Quotes> = self.post_json("/prices", chunk).await?;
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

    /// Get last trade price for a token
    pub async fn get_last_trade_price(&self, token_id: &str) -> Result<Value> {
        self.get_json("/last-trade-price", &[("token_id", token_id)])
            .await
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

    /// Get sampling markets with pagination
    pub async fn get_sampling_markets(&self, next_cursor: Option<&str>) -> Result<MarketsResponse> {
        self.public_page("/sampling-markets", next_cursor).await
    }

    /// Get sampling simplified markets with pagination
    pub async fn get_sampling_simplified_markets(
        &self,
        next_cursor: Option<&str>,
    ) -> Result<SimplifiedMarketsResponse> {
        self.public_page("/sampling-simplified-markets", next_cursor)
            .await
    }

    /// Get markets with pagination
    pub async fn get_markets(&self, next_cursor: Option<&str>) -> Result<MarketsResponse> {
        self.public_page("/markets", next_cursor).await
    }

    /// Get simplified markets with pagination
    pub async fn get_simplified_markets(
        &self,
        next_cursor: Option<&str>,
    ) -> Result<SimplifiedMarketsResponse> {
        self.public_page("/simplified-markets", next_cursor).await
    }

    async fn public_page<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        cursor: Option<&str>,
    ) -> Result<T> {
        let query = [("next_cursor", cursor.unwrap_or(FIRST_PAGE))];
        self.get_json(endpoint, &query).await
    }

    /// Get single market by condition ID
    pub async fn get_market(&self, condition_id: &str) -> Result<Market> {
        self.get_json(&format!("/markets/{condition_id}"), &[])
            .await
    }

    /// Get market trades events
    pub async fn get_market_trades_events(&self, condition_id: &str) -> Result<Value> {
        self.get_json(&format!("/live-activity/events/{condition_id}"), &[])
            .await
    }
}

#[cfg(test)]
mod tests {
    use crate::client::tests::{create_test_client, reconciliation_client};
    use crate::types::{ClobMarketDetails, Side};
    use crate::PolyfillError;
    use mockito::{Matcher, Server};
    use rust_decimal::Decimal;
    use serde::Deserialize;
    use serde_json::json;
    use std::str::FromStr;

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
    async fn incomplete_books_are_parse_errors() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let books = server
            .mock("POST", "/books")
            .with_body(r#"[{"asset_id":"123","bids":[],"asks":[]}]"#)
            .create_async()
            .await;
        assert!(matches!(
            client.get_order_books(&["123".into()]).await,
            Err(PolyfillError::Parse { .. })
        ));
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
                "../../tests/fixtures/clob_market_info_fee_enabled.json"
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
        assert!(!market.neg_risk);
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
                "../../tests/fixtures/clob_market_info_fee_free.json"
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
        assert!(!market.neg_risk);
        assert_eq!(market.rfq_enabled, Some(false));
        assert_eq!(market.is_blockaid_check_enabled, Some(true));
        assert_eq!(market.minimum_order_age_seconds, Some(0));
    }

    #[test]
    fn test_clob_market_info_missing_and_malformed_schedules() {
        let mut body: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/clob_market_info_fee_enabled.json"
        ))
        .unwrap();
        body.as_object_mut().unwrap().remove("fd");
        let market = ClobMarketDetails::deserialize(&body).unwrap();
        assert_eq!(market.fee_details, None);
        body["fd"] = serde_json::json!({"r": 0.05, "e": 1});
        let market = ClobMarketDetails::deserialize(&body).unwrap();
        assert!(!market.fee_details.unwrap().taker_only);
        for invalid in [
            serde_json::json!({"r": "invalid", "e": 1, "to": true}),
            serde_json::json!({"r": 0.05, "e": 1.5, "to": true}),
            serde_json::json!({"e": 1, "to": true}),
        ] {
            body["fd"] = invalid;
            assert!(ClobMarketDetails::deserialize(&body).is_err());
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
}
