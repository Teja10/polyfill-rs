//! Order signing, submission and cancellation.

use super::{redact_error, ClobClient};
use crate::errors::{retry_after, PolyfillError, Result};
use crate::types::{
    order_body, CancelResponse, CancelScope, MarketOrderArgs, OrderArgs, OrderBookSummary,
    OrderRules, PlacementStatus, SignedOrder, Submission, TimeInForce,
};
use crate::utils::time::now_secs;
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;

/// Lowercase text of the documented errors that do not prove a refusal: the exchange already has
/// the order, holds it for a delayed match, lost its state, or hid the original status.
const UNPROVEN_REFUSALS: [&str; 4] = [
    "duplicated",
    "order match delayed",
    "could not process order",
    "context canceled",
];

/// Decide what the reply to `POST /order` proves about the order signed as `id`.
///
/// The `success`, `orderID` and `errorMsg` fields and the three placement statuses follow
/// <https://docs.polymarket.com/api-reference/trade/post-a-new-order>. HTTP errors carry `error`
/// instead: <https://docs.polymarket.com/resources/error-codes>. A status missing from those
/// pages, such as `unmatched`, proves nothing.
fn classify_submission(id: &str, status: u16, body: &[u8]) -> Submission {
    #[derive(Deserialize)]
    struct Reply {
        success: Option<bool>,
        #[serde(rename = "orderID")]
        order_id: Option<String>,
        status: Option<String>,
        #[serde(rename = "errorMsg")]
        error_msg: Option<String>,
        error: Option<String>,
    }

    let raw = || String::from_utf8_lossy(body).into_owned();
    let unknown = || Submission::Unknown(PolyfillError::api(status, raw()));
    let refused = |reason: Option<String>| {
        let reason = reason.filter(|text| !text.is_empty()).unwrap_or_else(raw);
        let folded = reason.to_ascii_lowercase();
        let error = PolyfillError::api(status, reason);
        if UNPROVEN_REFUSALS.iter().any(|text| folded.contains(text)) {
            Submission::Unknown(error)
        } else {
            Submission::Rejected(error)
        }
    };
    let reply = serde_json::from_slice::<Reply>(body);
    match (status, reply) {
        (200..=299, Ok(reply)) => {
            let names_order = reply.order_id.as_deref() == Some(id);
            match (names_order, reply.success, reply.status.as_deref()) {
                (false, Some(false), _) => refused(reply.error_msg),
                // A refusal that names the order contradicts itself.
                (false, _, _) | (true, Some(false), _) => unknown(),
                (true, _, Some("live")) => Submission::Accepted(PlacementStatus::Live),
                (true, _, Some("matched")) => Submission::Accepted(PlacementStatus::Matched),
                (true, _, Some("delayed")) => Submission::Accepted(PlacementStatus::Delayed),
                (true, _, _) => unknown(),
            }
        },
        // The exchange answers 401 for any error containing "unauthorized" and 404 for any
        // containing "not found", whatever their cause.
        (400 | 402 | 403 | 405..=407 | 409..=499, reply) => {
            refused(reply.ok().and_then(|reply| reply.error))
        },
        // Timeouts and redirects do not say whether the order was placed. The documentation calls
        // some 5xx replies refusals, such as `order timed out`. They stay unknown on purpose:
        // that costs one lookup, while a wrong refusal could duplicate the order.
        _ => unknown(),
    }
}

impl ClobClient {
    /// Sign a limit order under `rules`, timestamped `now_ms` (Unix milliseconds). Sends nothing.
    ///
    /// # Errors
    ///
    /// Fails without a signer, or on arguments that break the rules.
    pub fn create_order(
        &self,
        order_args: &OrderArgs,
        rules: &OrderRules,
        now_ms: u64,
    ) -> Result<SignedOrder> {
        self.order_builder()?
            .create_order(order_args, rules, now_ms)
    }

    /// Sign a market BUY that fills from `book`, timestamped `now_ms` (Unix milliseconds).
    /// Sends nothing; pass a fresh [`Self::get_order_book`] snapshot.
    ///
    /// # Errors
    ///
    /// Fails without a signer, if `book` is for another token or conflicts with `rules`, if its
    /// asks cannot cover the spend, or if the price would exceed `order_args.max_price`.
    pub fn create_market_order(
        &self,
        order_args: &MarketOrderArgs,
        mut book: OrderBookSummary,
        rules: &OrderRules,
        now_ms: u64,
    ) -> Result<SignedOrder> {
        let order_builder = self.order_builder()?;
        if book.asset_id != order_args.token_id
            || book.tick_size != rules.tick_size
            || book.route()? != rules.route
        {
            return Err(PolyfillError::validation(
                "Order book conflicts with the order rules",
            ));
        }
        book.asks.sort_unstable_by_key(|ask| ask.price);
        let price = order_builder.calculate_market_price(&book.asks, order_args.amount)?;
        order_builder.create_market_order(order_args, price, rules, now_ms)
    }

    /// Submit `order` once and report what the exchange's reply proves. Never replayed.
    ///
    /// Dropping this future after its first poll, for example when a `tokio::time::timeout`
    /// around it expires, can leave the order live. Treat it as [`Submission::Unknown`].
    ///
    /// # Errors
    ///
    /// An error means nothing was sent: missing credentials, an incompatible or too-near
    /// `time_in_force`, or a failed connection. A failure after sending is
    /// [`Submission::Unknown`] instead.
    pub async fn submit(
        &self,
        order: &SignedOrder,
        time_in_force: TimeInForce,
    ) -> Result<Submission> {
        let (_, creds) = self.l2_auth()?;
        let body = order_body(order, &creds.api_key, time_in_force, now_secs())?;
        let request = self
            .signed_request(Method::POST, "/order", Some(serde_json::to_vec(&body)?))?
            .header("Accept", "application/json")
            .header("Origin", "https://polymarket.com")
            .header("Referer", "https://polymarket.com/");
        let (response, signature) = match self.execute_signed(request).await {
            Ok(reply) => reply,
            // Building the request and connecting both precede the first byte sent.
            Err(error) if error.is_builder() || error.is_connect() => return Err(error.into()),
            Err(error) => return Ok(Submission::Unknown(error.into())),
        };

        let status = response.status().as_u16();
        let hint = retry_after(response.headers());
        let mut submission = match response.bytes().await {
            Ok(body) => classify_submission(&order.id, status, &body),
            // Without its reason, even a refusal status proves nothing.
            Err(error) => Submission::Unknown(error.into()),
        };
        if let Submission::Rejected(PolyfillError::Api {
            message,
            retry_after,
            ..
        })
        | Submission::Unknown(PolyfillError::Api {
            message,
            retry_after,
            ..
        }) = &mut submission
        {
            redact_error(message, creds, &signature);
            *retry_after = hint;
        }
        Ok(submission)
    }

    /// Cancel exactly one scope, returning confirmed IDs and per-ID failure reasons.
    /// Returns an error for empty selectors, authentication, HTTP or decoding failures.
    pub async fn cancel(&self, scope: CancelScope<'_>) -> Result<CancelResponse> {
        let blank = |id: &str| id.trim().is_empty();
        let selector = |key: &str, id: &str| Some(json!({ key: id }).to_string().into_bytes());
        let (endpoint, body) = match scope {
            CancelScope::All => ("/cancel-all", None),
            CancelScope::Orders(ids) if !ids.is_empty() && !ids.iter().any(|id| blank(id)) => {
                ("/orders", Some(serde_json::to_vec(ids)?))
            },
            CancelScope::Order(id) if !blank(id) => ("/order", selector("orderID", id)),
            CancelScope::Market(id) if !blank(id) => {
                ("/cancel-market-orders", selector("market", id))
            },
            CancelScope::Asset(id) if !blank(id) => {
                ("/cancel-market-orders", selector("asset_id", id))
            },
            _ => return Err(PolyfillError::validation("Empty cancellation selector")),
        };
        self.signed_json(self.signed_request(Method::DELETE, endpoint, body)?)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::classify_submission;
    use crate::client::tests::{create_test_client_with_auth, reconciliation_client};
    use crate::errors::tests::cut_reply;
    use crate::types::{
        OrderArgs, OrderRules, PlacementStatus, Route, Side, SignedOrder, Submission, TimeInForce,
    };
    use crate::{
        ApiCredentials, CancelOutcome, CancelResponse, CancelScope, ClobClient, PolyfillError,
    };
    use alloy_primitives::B256;
    use mockito::{Matcher, Server};
    use rust_decimal::Decimal;
    use serde_json::json;
    use std::time::Duration;
    use tokio::net::TcpListener;

    const NOW_MS: u64 = 1_777_000_000_123;

    fn rules(route: Route) -> OrderRules {
        OrderRules {
            route,
            tick_size: Decimal::new(1, 2),
            minimum_order_size: Decimal::from(5),
            builder: B256::ZERO,
        }
    }

    #[test]
    fn sparse_cancellation_requires_explicit_confirmation() {
        let success: CancelResponse = serde_json::from_str(r#"{"canceled":["a"]}"#).unwrap();
        assert_eq!(success.outcome("a"), CancelOutcome::Canceled);
        assert_eq!(success.outcome("missing"), CancelOutcome::Unconfirmed);

        let failure: CancelResponse =
            serde_json::from_str(r#"{"canceled":["a"],"not_canceled":{"a":"matched"}}"#).unwrap();
        assert_eq!(failure.outcome("a"), CancelOutcome::Refused("matched"));
        assert_eq!(failure.outcome("missing"), CancelOutcome::Unconfirmed);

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
            assert_eq!(result.outcome("a"), CancelOutcome::Canceled);
            assert_eq!(
                result.outcome("b"),
                CancelOutcome::Refused("already matched")
            );
            assert_eq!(result.outcome("unknown"), CancelOutcome::Unconfirmed);
            mock.assert_async().await;
        }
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
            minimum_market_buy_cash: Decimal::ONE,
        };
        let snapshot = client.get_order_book("123").await.unwrap();
        let signed = client
            .create_market_order(&args, snapshot, &rules(Route::V2), NOW_MS)
            .unwrap();
        assert_eq!(signed.maker_amount(), "1010000");
        assert_eq!(signed.taker_amount(), "1942300");
        book.assert_async().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn market_buy_requires_matching_book_and_fresh_price_within_cap() {
        const V2: Route = Route::V2;
        const CTF: Route = Route::Ctf { neg_risk: false };
        let args = crate::MarketOrderArgs {
            token_id: "123".into(),
            amount: Decimal::ONE,
            max_price: Decimal::new(50, 2),
            minimum_market_buy_cash: Decimal::ONE,
        };
        for (version, route, asset, risk, ask, accepted) in [
            (None, CTF, "123", false, "0.50", true),
            (None, V2, "123", false, "0.50", false),
            (Some(json!("v2")), CTF, "123", false, "0.50", false),
            (Some(json!("v3")), V2, "123", false, "0.50", false),
            (Some(json!(null)), CTF, "123", false, "0.50", false),
            (Some(json!("v2")), V2, "456", false, "0.50", false),
            (None, CTF, "123", true, "0.50", false),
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
            let result = client
                .get_order_book("123")
                .await
                .and_then(|book| client.create_market_order(&args, book, &rules(route), NOW_MS));
            assert_eq!(result.is_ok(), accepted, "{body}: {result:?}");
            book.assert_async().await;
        }
    }

    #[test]
    fn submission_outcome_follows_status_then_id() {
        // None marks an unknown outcome and Err a refusal with its reason. Every refusal is an
        // API error with the reply's status.
        for (status, body, expected) in [
            (
                200,
                r#"{"success":true,"orderID":"id","status":"live","errorMsg":""}"#,
                Some(Ok(PlacementStatus::Live)),
            ),
            (
                201,
                r#"{"orderID":"id","status":"matched"}"#,
                Some(Ok(PlacementStatus::Matched)),
            ),
            (
                200,
                r#"{"orderID":"id","status":"delayed"}"#,
                Some(Ok(PlacementStatus::Delayed)),
            ),
            (200, r#"{"orderID":"id","status":"unmatched"}"#, None),
            (
                200,
                r#"{"success":true,"orderID":"id","status":"canceled","errorMsg":"no"}"#,
                None,
            ),
            (200, r#"{"orderID":"id"}"#, None),
            (200, r#"{"orderID":"other","status":"live"}"#, None),
            (
                200,
                r#"{"success":true,"orderID":"","status":"","errorMsg":"no"}"#,
                None,
            ),
            (
                200,
                r#"{"success":false,"orderID":"","status":"","errorMsg":"no"}"#,
                Some(Err("no")),
            ),
            (
                200,
                r#"{"success":false,"errorMsg":""}"#,
                Some(Err(r#"{"success":false,"errorMsg":""}"#)),
            ),
            (
                200,
                r#"{"success":false,"orderID":"id","status":"live","errorMsg":"no"}"#,
                None,
            ),
            (
                200,
                r#"{"success":false,"orderID":"","errorMsg":"order is invalid. Duplicated."}"#,
                None,
            ),
            (
                200,
                r#"{"success":false,"errorMsg":"order match delayed due to market conditions"}"#,
                None,
            ),
            (
                200,
                r#"{"success":"false","orderID":"id","status":"live"}"#,
                None,
            ),
            (200, "", None),
            (302, "", None),
            (400, r#"{"error":"no"}"#, Some(Err("no"))),
            (400, r#"{"error":"order id is invalid. Duplicated."}"#, None),
            (400, r#"{"error":"Context Canceled"}"#, None),
            (400, "context canceled", None),
            (422, r#"{"error":"could not process order"}"#, None),
            (
                400,
                r#"{"error":"order match delayed due to market conditions"}"#,
                None,
            ),
            (
                400,
                r#"{"error":"order expired while held for the market's taker delay"}"#,
                Some(Err("order expired while held for the market's taker delay")),
            ),
            (404, r#"{"error":"market not found"}"#, None),
            (401, r#"{"error":"Unauthorized"}"#, None),
            (403, "plain text", Some(Err("plain text"))),
            (408, r#"{"error":"no"}"#, None),
            (425, "", Some(Err(""))),
            (429, r#"{"error":"no"}"#, Some(Err("no"))),
            (500, r#"{"error":"no"}"#, None),
            (503, r#"{"orderID":"id","status":"live"}"#, None),
        ] {
            let actual = classify_submission("id", status, body.as_bytes());
            let actual = match &actual {
                Submission::Accepted(status) => Some(Ok(*status)),
                Submission::Rejected(PolyfillError::Api {
                    status: refusal,
                    message,
                    ..
                }) if *refusal == status => Some(Err(message.as_str())),
                // The reply is the only evidence of what happened, so its text must survive.
                Submission::Unknown(PolyfillError::Api {
                    status: actual,
                    message,
                    ..
                }) if *actual == status
                    && body.contains(message.as_str())
                    && message.is_empty() == body.is_empty() =>
                {
                    None
                },
                Submission::Rejected(error) | Submission::Unknown(error) => {
                    panic!("{status} {body}: {error:?}")
                },
            };
            assert_eq!(actual, expected, "{status} {body}");
        }
    }

    const POST_ONLY: TimeInForce = TimeInForce::Gtc { post_only: true };

    fn limit_order(client: &ClobClient, side: Side) -> SignedOrder {
        let args = OrderArgs::new("123", Decimal::new(5, 1), Decimal::from(5), side);
        client
            .create_order(&args, &rules(Route::V2), NOW_MS)
            .unwrap()
    }

    #[tokio::test]
    async fn refusals_keep_the_retry_hint_and_hide_credentials() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let mock = server
            .mock("POST", "/order")
            .with_status(425)
            .with_header("retry-after", "7")
            .with_body(r#"{"error":"restarting, fixture"}"#)
            .create_async()
            .await;
        let order = limit_order(&client, Side::SELL);
        let Submission::Rejected(error) = client.submit(&order, POST_ONLY).await.unwrap() else {
            panic!("expected a refusal");
        };
        assert!(error.is_retryable());
        assert!(matches!(
            error,
            PolyfillError::Api { status: 425, message, retry_after: Some(delay) }
                if message == "restarting, [redacted]" && delay == Duration::from_secs(7)
        ));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn unrecognized_replies_keep_their_redacted_text() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let order = limit_order(&client, Side::SELL);
        let reply = |detail: &str| {
            json!({
                "success": true, "orderID": order.id(), "status": "canceled",
                "errorMsg": format!("order couldn't be fully filled for {detail}")
            })
            .to_string()
        };
        let mock = server
            .mock("POST", "/order")
            .with_body(reply("fixture"))
            .create_async()
            .await;
        let submission = client.submit(&order, POST_ONLY).await.unwrap();
        assert!(matches!(
            submission,
            Submission::Unknown(PolyfillError::Api { status: 200, message, .. })
                if message == reply("[redacted]")
        ));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn refusal_without_a_readable_reason_is_unknown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = reconciliation_client(&format!("http://{}", listener.local_addr().unwrap()));
        let order = limit_order(&client, Side::SELL);
        let (submission, ()) =
            tokio::join!(client.submit(&order, POST_ONLY), cut_reply(&listener, 400));
        assert!(matches!(
            submission,
            Ok(Submission::Unknown(PolyfillError::Network { .. }))
        ));
    }

    #[tokio::test]
    async fn submit_posts_the_signed_fields() {
        let mut server = Server::new_async().await;
        let client = reconciliation_client(&server.url());
        let order = limit_order(&client, Side::SELL);
        let mut signed = serde_json::to_value(&order).unwrap();
        signed["expiration"] = json!("0");
        let expected = json!({
            "order": signed, "owner": "fixture", "orderType": "GTC",
            "postOnly": true, "deferExec": false
        });
        let mock = server
            .mock("POST", "/order")
            .match_body(Matcher::Json(expected))
            .with_body(json!({"orderID": order.id(), "status": "live"}).to_string())
            .create_async()
            .await;
        assert!(matches!(
            client.submit(&order, POST_ONLY).await.unwrap(),
            Submission::Accepted(PlacementStatus::Live)
        ));
        mock.assert_async().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_lifetimes_never_post() {
        let mut server = Server::new_async().await;
        let mock = server.mock("POST", "/order").expect(0).create_async().await;
        let mut client = create_test_client_with_auth(&server.url());
        client.set_api_creds(ApiCredentials::default());
        let buy = limit_order(&client, Side::BUY);
        let sell = limit_order(&client, Side::SELL);
        let expired = TimeInForce::Gtd {
            expires_at: NOW_MS / 1000,
            post_only: false,
        };
        for (order, time_in_force) in [
            (&sell, expired),
            (&buy, TimeInForce::Fak),
            (&buy, TimeInForce::Fok),
        ] {
            assert!(matches!(
                client.submit(order, time_in_force).await,
                Err(PolyfillError::Validation { .. })
            ));
        }
        mock.assert_async().await;
    }
}
