//! Fee estimation and order submission test
//!
//! Without PRIVATE_KEY, estimate fees for sampling markets only. With PRIVATE_KEY, use
//! the target book and submit live orders. Even a post-only bid can fill before cancellation.
//!
//! Environment variables for live orders:
//! - PRIVATE_KEY: Ethereum private key for signing orders
//! - MINIMUM_MARKET_BUY_CASH: applicable USD minimum for the test market
//! - MARKET_BUY_MAX_PRICE: explicit maximum USD per share, strictly between 0 and 1.
//!   The maker test skips bids above this same ceiling.
//!   The displayed ask is only a snapshot. Filling across levels and rounding shares
//!   down can raise the signed cash per share. The SDK rejects orders above your cap.
//! - POLYMARKET_FUNDER: account holding collateral and positions
//! - POLYMARKET_SIG_TYPE: 0 EOA, 1 proxy, 2 Safe, 3 deposit wallet
//! - POLYMARKET_API_KEY, POLYMARKET_SECRET, POLYMARKET_PASSPHRASE: supply all three
//!   or omit all three to create or derive credentials.

use std::borrow::Cow;
use std::env::VarError;

use alloy_primitives::U256;
use polyfill_rs::errors::OrderErrorKind;
use polyfill_rs::types::SignedOrderRequest;
use polyfill_rs::{
    calculate_fee, CancelScope, ClobClient, ClobFeeDetails, FeeRole, MarketOrderArgs, OrderArgs,
    OrderSummary, OrderType, PolyfillError, Result, Side, SignedOrderWithHash, Wallet,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::Value;
use tracing::{info, warn};

// Greenland market YES token for live order testing
const GREENLAND_YES_TOKEN: &str =
    "5161623255678193352839985156330393796378434470119114669671615782853260939535";

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging
    tracing_subscriber::fmt::init();

    info!("Polymarket Fee Estimation Test");
    info!("==============================");

    // Load environment variables
    dotenv::dotenv().ok();

    match std::env::var("PRIVATE_KEY") {
        Ok(private_key) => {
            let buy = market_buy_args(
                std::env::var("MARKET_BUY_MAX_PRICE").ok().as_deref(),
                std::env::var("MINIMUM_MARKET_BUY_CASH").ok().as_deref(),
            )?;
            info!(
                "Live market BUY: ${} at most ${} per share",
                buy.amount, buy.max_price
            );
            let client = setup_authenticated_client(&private_key).await?;
            test_order_submission(&client, &buy).await?;
        },
        Err(VarError::NotPresent) => {
            info!("No PRIVATE_KEY: estimating fees without submitting orders");
            let client = ClobClient::new("https://clob.polymarket.com");
            estimate_fees_from_market_info(&client).await?;
        },
        Err(VarError::NotUnicode(_)) => {
            return Err(PolyfillError::config("Invalid PRIVATE_KEY"));
        },
    }

    info!("\nFee test completed successfully!");
    Ok(())
}

/// Estimate fees from V2 market info for active sampling markets.
async fn estimate_fees_from_market_info(client: &ClobClient) -> Result<()> {
    info!("Fetching sampling markets for fee estimation...");

    // Get sampling markets and filter for 15-minute crypto markets
    let markets = client.get_sampling_markets(None).await?;

    let mut estimated_count = 0;

    for market in markets.data.iter() {
        // Check if this is a 15-minute crypto market
        let q = market.question.to_lowercase();
        let is_15min = q.contains("bitcoin")
            && q.contains("up or down")
            && ((q.contains(":00") && q.contains(":15"))
                || (q.contains(":15") && q.contains(":30"))
                || (q.contains(":30") && q.contains(":45"))
                || (q.contains(":45") && q.contains(":00")));

        if !market.active || market.closed || !is_15min {
            continue;
        }

        let market_info = client.get_clob_market_info(&market.condition_id).await?;
        let Some(schedule) = market_info.fee_details else {
            warn!("Skipping market without a fee schedule");
            continue;
        };

        for token in &market.tokens {
            if token.token_id.is_empty() {
                continue;
            }

            let price = token.price;
            if price <= dec!(0) || price >= dec!(1) {
                continue;
            }

            let estimated_fee = calculate_fee(dec!(100), price, &schedule, FeeRole::Taker)?;
            estimated_count += 1;
            info!(
                "  {} ({:.20}): price={:.4}, fee={} for 100 shares",
                token.outcome, token.token_id, price, estimated_fee
            );

            // Limit to avoid too many API calls
            if estimated_count >= 10 {
                break;
            }
        }

        if estimated_count >= 10 {
            break;
        }
    }

    if estimated_count == 0 {
        warn!("No 15-minute markets found for estimation");
    }

    info!("Fee estimation complete!");
    Ok(())
}

fn market_buy_args(max_price: Option<&str>, cash: Option<&str>) -> Result<MarketOrderArgs> {
    let max_price = max_price
        .and_then(|value| Decimal::from_str_exact(value).ok())
        .filter(|price| *price > Decimal::ZERO && *price < Decimal::ONE)
        .ok_or_else(|| {
            PolyfillError::validation(
                "Set MARKET_BUY_MAX_PRICE to a decimal strictly between 0 and 1",
            )
        })?;
    let amount = cash
        .and_then(|value| Decimal::from_str_exact(value).ok())
        .filter(|amount| *amount > dec!(0) && amount.normalize().scale() <= 2)
        .ok_or_else(|| PolyfillError::validation("Set MINIMUM_MARKET_BUY_CASH in whole cents"))?;
    Ok(MarketOrderArgs {
        token_id: GREENLAND_YES_TOKEN.to_owned(),
        amount,
        max_price,
    })
}

/// Set up authenticated client for order submission
async fn setup_authenticated_client(private_key: &str) -> Result<ClobClient> {
    let signer = private_key
        .parse::<alloy_signer_local::PrivateKeySigner>()
        .map_err(|_| PolyfillError::config("Invalid PRIVATE_KEY"))?;
    let maker = std::env::var("POLYMARKET_FUNDER")
        .map_err(|_| PolyfillError::config("POLYMARKET_FUNDER not set"))?
        .parse()
        .map_err(|_| PolyfillError::config("Invalid POLYMARKET_FUNDER"))?;
    let signature_type = std::env::var("POLYMARKET_SIG_TYPE")
        .map_err(|_| PolyfillError::config("POLYMARKET_SIG_TYPE not set"))?
        .parse()
        .map_err(|_| PolyfillError::config("Invalid POLYMARKET_SIG_TYPE"))?;
    let wallet = Wallet::from_parts(signature_type, maker, signer.address())?;
    let mut client =
        ClobClient::with_l1_headers("https://clob.polymarket.com", private_key, 137, wallet)?;

    let credentials = match (
        std::env::var("POLYMARKET_API_KEY"),
        std::env::var("POLYMARKET_SECRET"),
        std::env::var("POLYMARKET_PASSPHRASE"),
    ) {
        (Ok(api_key), Ok(secret), Ok(passphrase))
            if !api_key.is_empty() && !secret.is_empty() && !passphrase.is_empty() =>
        {
            polyfill_rs::ApiCredentials {
                api_key,
                secret,
                passphrase,
            }
        },
        (Err(VarError::NotPresent), Err(VarError::NotPresent), Err(VarError::NotPresent)) => {
            client.create_or_derive_api_key().await?
        },
        _ => return Err(PolyfillError::config("Supply all API credentials or none")),
    };
    client.set_api_creds(credentials);
    Ok(client)
}

/// A signed BUY's taker amount is the rounded share count in millionths, not the cash spend.
fn estimate_buy_fee(
    order: &SignedOrderRequest,
    price: Decimal,
    schedule: &ClobFeeDetails,
) -> Result<Decimal> {
    let units = order
        .taker_amount()
        .parse::<u64>()
        .map_err(|_| PolyfillError::validation("Invalid signed BUY share quantity"))?;
    let shares = Decimal::from_i128_with_scale(i128::from(units), 6);
    calculate_fee(shares, price, schedule, FeeRole::Taker)
}

/// Join the highest usable bid, or rest at the minimum tick if there is room.
fn passive_bid(
    bids: &[OrderSummary],
    ask: Decimal,
    tick: Decimal,
    max_price: Decimal,
) -> Option<Decimal> {
    let upper_bound = ask.min(Decimal::ONE);
    if tick <= Decimal::ZERO || tick >= upper_bound {
        return None;
    }
    bids.iter()
        .filter(|bid| bid.size > Decimal::ZERO)
        .map(|bid| bid.price)
        .filter(|&price| price >= tick && price < upper_bound && price % tick == Decimal::ZERO)
        .max()
        .or(Some(tick))
        .filter(|&price| price <= max_price)
}

// Exchange messages can echo signed requests. Report only known, static descriptions.
fn rejection_reason(message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    if message.trim() == "matched" {
        return "matched";
    }
    if message.contains("not enough balance / allowance")
        || message.contains("insufficient balance / allowance")
    {
        return "insufficient balance / allowance";
    }
    if message.contains("not enough balance") || message.contains("insufficient balance") {
        return "insufficient balance";
    }
    if message.contains("not enough allowance") || message.contains("insufficient allowance") {
        return "insufficient allowance";
    }
    [
        "insufficient funds",
        "funding",
        "invalid signature",
        "insufficient liquidity",
        "already filled",
        "already matched",
        "already canceled or matched",
        "already canceled",
        "not found",
    ]
    .into_iter()
    .find(|reason| message.contains(*reason))
    .unwrap_or("exchange rejection (details withheld)")
}

fn request_failure(error: PolyfillError) -> Cow<'static, str> {
    match error {
        PolyfillError::Api {
            status, message, ..
        } => format!("HTTP {status}: {}", rejection_reason(&message)).into(),
        PolyfillError::Parse { .. } => "response decoding failed".into(),
        PolyfillError::Order { kind, .. } => format!("{kind:?}").into(),
        _ => error.category().into(),
    }
}

fn validate_post(
    post: Result<Value>,
    expected_id: &str,
) -> std::result::Result<Value, Cow<'static, str>> {
    let response = post.map_err(request_failure)?;
    let error_msg = response.get("errorMsg");
    if response
        .get("success")
        .is_some_and(|ok| ok.as_bool() != Some(true))
        || error_msg.is_some_and(|msg| msg.as_str() != Some(""))
    {
        let reason = error_msg
            .and_then(Value::as_str)
            .map_or("success not confirmed", rejection_reason);
        return Err(reason.into());
    }
    if response.get("orderID").and_then(Value::as_str) != Some(expected_id) {
        return Err("missing or mismatched orderID".into());
    }
    Ok(response)
}

async fn post_and_cancel_maker(
    client: &ClobClient,
    maker: SignedOrderWithHash,
    max_price: Decimal,
) -> Result<()> {
    let cash = maker
        .order
        .maker_amount()
        .parse::<u64>()
        .map_err(|_| PolyfillError::validation("Invalid signed BUY cash quantity"))?;
    let shares = maker
        .order
        .taker_amount()
        .parse::<u64>()
        .map_err(|_| PolyfillError::validation("Invalid signed BUY share quantity"))?;
    // Compare signed millionths exactly, even with a 28-place ceiling.
    if U256::from(cash) * U256::from(10_u128.pow(max_price.scale()))
        > U256::from(shares) * U256::from(max_price.mantissa().unsigned_abs())
    {
        return Err(PolyfillError::validation(
            "Signed maker BUY exceeds maximum price",
        ));
    }
    let id = maker.expected_order_id;
    info!("    Posting post-only maker order: {id}");
    // A failed POST can still leave a resting order. Never retry or trust a returned
    // ID as the cancellation target, and defer propagating POST errors until cleanup.
    let post = client
        .post_order_with_options(maker.order, OrderType::GTC, true)
        .await;
    let posted = validate_post(post, &id).map(drop);
    if posted.is_err() {
        warn!("    Maker post unconfirmed; attempting cancellation for {id}");
    }
    let reason = match client.cancel(CancelScope::Order(&id)).await {
        Ok(response) if response.is_canceled(&id) => {
            info!("    Maker cancellation confirmed: {id}");
            return posted.map_err(|reason| {
                PolyfillError::order(
                    format!("Maker post unconfirmed for {id}: {reason}"),
                    OrderErrorKind::ExecutionFailed,
                )
            });
        },
        Ok(response) => response
            .not_canceled
            .get(&id)
            .map_or("missing confirmation", |reason| rejection_reason(reason))
            .into(),
        Err(error) => request_failure(error),
    };
    let cleanup = format!(
        "Maker cancellation not confirmed: {reason}; reconcile order {id} before continuing"
    );
    Err(PolyfillError::order(
        match posted {
            Ok(()) => cleanup,
            Err(reason) => format!("Maker post unconfirmed: {reason}; {cleanup}"),
        },
        OrderErrorKind::CancellationFailed,
    ))
}

fn confirm_taker(post: Result<Value>, id: &str) -> Result<()> {
    let reason = match validate_post(post, id) {
        Ok(response) => match response.get("status").and_then(Value::as_str) {
            Some(status)
                if status.eq_ignore_ascii_case("matched")
                    || status.eq_ignore_ascii_case("filled") =>
            {
                return Ok(());
            },
            Some(_) => "status did not confirm a fill".into(),
            None => "missing status".into(),
        },
        Err(reason) => reason,
    };
    Err(PolyfillError::order(
        format!("Taker execution unconfirmed for {id}: {reason}; reconcile before retrying"),
        OrderErrorKind::ExecutionFailed,
    ))
}

/// Test maker and taker order submission
async fn test_order_submission(client: &ClobClient, buy: &MarketOrderArgs) -> Result<()> {
    info!("Testing order submission on Greenland market...");

    // Get order book to find current prices
    let order_book = client.get_order_book(&buy.token_id).await?;
    if order_book.asset_id != buy.token_id || order_book.market.trim().is_empty() {
        return Err(PolyfillError::validation(
            "Order book has the wrong asset or no condition ID",
        ));
    }

    let Some(best_ask) = order_book.asks.iter().min_by_key(|ask| ask.price) else {
        warn!("No asks in order book, skipping taker order test");
        return Ok(());
    };
    let market_info = client.get_clob_market_info(&order_book.market).await?;
    let mut options = market_info.order_options(&order_book.market, &buy.token_id)?;
    options.minimum_market_buy_cash = Some(buy.amount);
    let tick_size = market_info.minimum_tick_size;
    info!("  Tick size: {}", tick_size);
    let min_size = market_info.minimum_order_size;
    let schedule = market_info
        .fee_details
        .ok_or_else(|| PolyfillError::validation("Market fee schedule unavailable"))?;

    // Test 1: Maker order (passive, resting on book)
    info!("\n  [Test 1] Maker Order");

    if let Some(price) = passive_bid(&order_book.bids, best_ask.price, tick_size, buy.max_price) {
        let args = OrderArgs::new(&buy.token_id, price, min_size, Side::BUY);
        let maker = client.create_order(&args, 0, &options).await?;
        post_and_cancel_maker(client, maker, buy.max_price).await?;
    } else {
        warn!("    No passive bid within the price ceiling; skipping maker order");
    }

    // Test 2: Taker order (crossing, taking liquidity)
    info!("\n  [Test 2] Taker Order");
    let taker = client.create_market_order(buy, &options).await?;
    let estimated_fee = estimate_buy_fee(&taker.order, best_ask.price, &schedule)?;
    info!(
        "    Displayed ask: {}, estimated fee at ask: {}, maximum signed USD/share: {}",
        best_ask.price, estimated_fee, buy.max_price
    );

    let id = taker.expected_order_id;
    info!("    Posting FOK taker order: {id}");
    let post = client.post_order(taker.order, OrderType::FOK).await;
    confirm_taker(post, &id)?;
    info!("    Taker execution confirmed: {id}");

    info!("\nOrder submission tests completed!");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use alloy_signer_local::PrivateKeySigner;
    use mockito::{Matcher, Server};
    use polyfill_rs::{orders::OrderBuilder, ApiCredentials, OrderOptions, OrderProtocol};
    use serde_json::json;

    #[test]
    fn best_passive_bid_ignores_crosses_and_off_grid_levels() {
        let bids = [dec!(0.01), dec!(0.49), dec!(0.495), dec!(0.5), dec!(0.51)].map(|price| {
            OrderSummary {
                price,
                size: dec!(1),
            }
        });
        let cap = dec!(0.49);
        assert_eq!(passive_bid(&bids, dec!(0.5), dec!(0.01), cap), Some(cap));
        assert_eq!(
            passive_bid(&[], dec!(0.05), dec!(0.01), cap),
            Some(dec!(0.01))
        );
        assert_eq!(passive_bid(&[], dec!(0.01), dec!(0.01), cap), None);
        assert_eq!(passive_bid(&bids, dec!(0.5), dec!(0), cap), None);
    }

    #[test]
    fn skips_over_cap_best_bid_instead_of_resting_lower() {
        let bids = [dec!(0.25), dec!(0.60)].map(|price| OrderSummary {
            price,
            size: dec!(5),
        });
        assert_eq!(passive_bid(&bids, dec!(0.61), dec!(0.01), dec!(0.30)), None);
        assert_eq!(passive_bid(&[], dec!(0.61), dec!(0.01), dec!(0.005)), None);
    }

    #[tokio::test]
    async fn invalid_live_key_fails_setup_without_deriving_credentials() {
        assert!(matches!(
            setup_authenticated_client("invalid").await,
            Err(PolyfillError::Config { .. })
        ));
    }

    #[tokio::test]
    async fn wrong_asset_or_missing_condition_is_not_an_empty_market() {
        let mut server = Server::new_async().await;
        let client = ClobClient::new(&server.url());
        let buy = market_buy_args(Some("0.5"), Some("1")).unwrap();
        for (asset, condition) in [("other", "market"), (GREENLAND_YES_TOKEN, " ")] {
            let book = server
                .mock("GET", "/book")
                .match_query(Matcher::UrlEncoded("token_id".into(), buy.token_id.clone()))
                .with_body(
                    json!({
                        "market": condition, "asset_id": asset, "timestamp": "1", "hash": "hash",
                        "bids": [], "asks": [], "tick_size": "0.01", "min_order_size": "5",
                        "neg_risk": false
                    })
                    .to_string(),
                )
                .create_async()
                .await;
            assert!(matches!(
                test_order_submission(&client, &buy).await,
                Err(PolyfillError::Validation { .. })
            ));
            book.assert_async().await;
        }
    }

    #[tokio::test]
    async fn maker_always_cancels_only_the_signed_id_and_requires_both_confirmations() {
        let mut server = Server::new_async().await;
        let client = ClobClient::with_l2_headers(
            &server.url(),
            &B256::from([42; 32]).to_string(),
            137,
            Wallet::Eoa,
            ApiCredentials {
                api_key: "fixture".into(),
                secret: "dGVzdA==".into(),
                passphrase: "fixture".into(),
            },
        )
        .unwrap();
        let options = OrderOptions {
            tick_size: Some(dec!(0.01)),
            minimum_order_size: Some(dec!(5)),
            ..OrderOptions::new(OrderProtocol::V2)
        };
        let expensive = OrderArgs::new(GREENLAND_YES_TOKEN, dec!(0.60), dec!(5), Side::BUY);
        let maker = client.create_order(&expensive, 0, &options).await.unwrap();
        let no_post = server
            .mock("POST", "/order")
            .match_body(Matcher::PartialJson(json!({"order": maker.order})))
            .expect(0)
            .create_async()
            .await;
        assert!(matches!(
            post_and_cancel_maker(&client, maker, dec!(0.30)).await,
            Err(PolyfillError::Validation { .. })
        ));
        no_post.assert_async().await;

        let args = OrderArgs::new(GREENLAND_YES_TOKEN, dec!(0.25), dec!(5), Side::BUY);
        for (status, body, canceled, succeeds) in [
            (503, "unavailable", true, false),
            (200, "{", true, false),
            (200, "{}", true, false),
            (200, r#"{"orderID":"foreign"}"#, true, false),
            (200, r#"{"orderID":"$id","success":false}"#, true, false),
            (400, "insufficient allowance: sensitive", false, false),
            (200, r#"{"orderID":"$id"}"#, false, false),
            (200, r#"{"orderID":"$id"}"#, true, true),
        ] {
            let maker = client.create_order(&args, 0, &options).await.unwrap();
            let id = &maker.expected_order_id;
            let post = server
                .mock("POST", "/order")
                .match_body(Matcher::PartialJson(json!({
                    "orderType": "GTC", "postOnly": true, "order": maker.order
                })))
                .with_status(status)
                .with_body(body.replace("$id", id))
                .expect(1)
                .create_async()
                .await;
            let cancellation = if canceled {
                json!({"canceled": [id]})
            } else if status == 400 {
                json!({"not_canceled": {(id): "already filled: sensitive"}})
            } else {
                json!({"canceled": ["foreign"]})
            };
            let cancel = server
                .mock("DELETE", "/order")
                .match_body(Matcher::Json(json!({"orderID": id})))
                .with_body(cancellation.to_string())
                .expect(1)
                .create_async()
                .await;
            let expected_id = id.clone();
            let result = post_and_cancel_maker(&client, maker, dec!(0.25)).await;
            post.assert_async().await;
            cancel.assert_async().await;
            assert_eq!(result.is_ok(), succeeds, "{body}: {result:?}");
            if let Err(error) = result {
                let message = error.to_string();
                assert!(message.contains(&expected_id));
                assert!(!format!("{error:?}").contains("sensitive"));
                if status == 400 {
                    assert!(message.contains("HTTP 400"));
                    assert!(message.contains("insufficient allowance"));
                    assert!(message.contains("already filled"));
                } else if !canceled {
                    assert!(message.contains("missing confirmation"));
                }
            }
        }
    }

    #[test]
    fn balance_and_allowance_metadata_do_not_imply_insufficiency() {
        assert_eq!(
            rejection_reason("already matched; balance updated"),
            "already matched"
        );
        assert_eq!(
            rejection_reason(r#"{"error":"invalid signature","balance":"100"}"#),
            "invalid signature"
        );
        assert_eq!(
            rejection_reason("allowance updated: sensitive"),
            "exchange rejection (details withheld)"
        );
        assert_eq!(
            rejection_reason("not enough balance / allowance: sensitive"),
            "insufficient balance / allowance"
        );
    }

    #[test]
    fn ambiguous_taker_execution_reports_signed_id_without_response_data() {
        for post in [
            Err(PolyfillError::Network {
                message: "sensitive request".into(),
                source: None,
            }),
            Err(PolyfillError::parse("sensitive response", None)),
            Ok(json!({"orderID": "sensitive", "status": "matched"})),
            Ok(json!({"orderID": "signed"})),
            Ok(json!({"orderID": "signed", "status": "sensitive"})),
            Ok(json!({"success": false, "errorMsg": "insufficient funds: sensitive"})),
        ] {
            let error = confirm_taker(post, "signed").unwrap_err();
            assert!(error
                .to_string()
                .contains("Taker execution unconfirmed for signed"));
            assert!(!format!("{error:?}").contains("sensitive"));
        }
        let matched = json!({"orderID": "signed", "status": "matched"});
        confirm_taker(Ok(matched), "signed").unwrap();
    }

    #[test]
    fn requires_an_exact_in_range_ceiling() {
        for cap in [
            None,
            Some(""),
            Some("invalid"),
            Some("-0.01"),
            Some("0"),
            Some("1"),
            Some("1.01"),
            Some("0.52000205941409668949183957169"),
        ] {
            assert!(market_buy_args(cap, Some("1.01")).is_err(), "{cap:?}");
        }
    }

    #[test]
    fn explicit_ceiling_must_cover_the_rounded_signed_price() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let options = OrderOptions {
            tick_size: Some(dec!(0.01)),
            minimum_market_buy_cash: Some(dec!(1.01)),
            ..OrderOptions::new(OrderProtocol::V2)
        };
        let sign = |cap| {
            let buy = market_buy_args(Some(cap), Some("1.01")).unwrap();
            builder.create_market_order(137, &buy, dec!(0.52), &options)
        };
        assert!(sign("0.52").is_err());
        assert!(sign("0.520001").is_err());
        let signed = sign("0.52001").unwrap();
        let schedule = ClobFeeDetails {
            fee_rate: dec!(0.05),
            fee_exponent: 1,
            taker_only: true,
        };
        // $1.01 at $0.52 signs 1.9423 shares, not 1.01 shares.
        assert_eq!(
            estimate_buy_fee(&signed.order, dec!(0.52), &schedule).unwrap(),
            dec!(0.02424)
        );
    }
}
