//! Fee estimation and order submission test
//!
//! This example:
//! 1. Estimates fees from V2 market info without adding fees to signed orders
//! 2. Tests maker and taker order submission on a test market
//!
//! Required environment variables:
//! - PRIVATE_KEY: Ethereum private key for signing orders
//! - MINIMUM_MARKET_BUY_CASH: applicable USD minimum for the test market
//! - MARKET_BUY_MAX_PRICE: explicit maximum USD per share, strictly between 0 and 1.
//!   The displayed ask is only a snapshot. Filling across levels and rounding shares
//!   down can raise the signed cash per share. The SDK rejects orders above your cap.
//! - POLYMARKET_API_KEY: API key (optional, will be derived if not set)
//! - POLYMARKET_SECRET: API secret (optional, will be derived if not set)
//! - POLYMARKET_PASSPHRASE: API passphrase (optional, will be derived if not set)

use polyfill_rs::{
    calculate_taker_fee, ClobClient, MarketOrderArgs, OrderArgs, OrderType, Result, Side,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tracing::{error, info, warn};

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

    // Create basic client for market-info lookups
    let client = ClobClient::new("https://clob.polymarket.com");

    // Part A: Estimate fees from market info
    info!("\n[Part A] Fee Estimation From Market Info");
    info!("--------------------------------------");
    estimate_fees_from_market_info(&client).await?;

    // Part B: Test live order submission (requires credentials)
    info!("\n[Part B] Live Order Submission Test");
    info!("------------------------------------");

    if let Ok(private_key) = std::env::var("PRIVATE_KEY") {
        let buy = market_buy_args(
            std::env::var("MARKET_BUY_MAX_PRICE").ok().as_deref(),
            std::env::var("MINIMUM_MARKET_BUY_CASH").ok().as_deref(),
        )?;
        info!(
            "Live market BUY: ${} at most ${} per share",
            buy.amount, buy.max_price
        );
        match setup_authenticated_client(&private_key).await {
            Ok(auth_client) => test_order_submission(&auth_client, &buy).await?,
            Err(e) => warn!("Skipping order submission test: {}", e),
        }
    } else {
        warn!("Set PRIVATE_KEY environment variable to enable order testing");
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

        for token in &market.tokens {
            if token.token_id.is_empty() {
                continue;
            }

            let price = token.price;
            if price <= dec!(0) || price >= dec!(1) {
                continue;
            }

            let estimated_fee = calculate_taker_fee(dec!(100), price, &market_info.fee_details);
            estimated_count += 1;
            info!(
                "  {} ({}): price={:.4}, fee={} for $100 quote",
                token.outcome,
                &token.token_id[..20],
                price,
                estimated_fee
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
            polyfill_rs::PolyfillError::validation(
                "Set MARKET_BUY_MAX_PRICE to a decimal strictly between 0 and 1",
            )
        })?;
    let amount = cash
        .and_then(|value| Decimal::from_str_exact(value).ok())
        .filter(|amount| *amount > dec!(0) && amount.normalize().scale() <= 2)
        .ok_or_else(|| {
            polyfill_rs::PolyfillError::validation("Set MINIMUM_MARKET_BUY_CASH in whole cents")
        })?;
    Ok(MarketOrderArgs {
        token_id: GREENLAND_YES_TOKEN.to_owned(),
        amount,
        max_price,
    })
}

/// Set up authenticated client for order submission
async fn setup_authenticated_client(private_key: &str) -> std::result::Result<ClobClient, String> {
    // Create client with L1 headers for order signing
    let mut client = ClobClient::with_l1_headers(
        "https://clob.polymarket.com",
        private_key,
        137, // Polygon mainnet
    );

    // Print wallet address
    if let Some(addr) = client.get_address() {
        info!("EOA (signer) address: {}", addr);
    }
    if let Some(proxy) = client.derive_proxy_address() {
        info!("Derived proxy address: {}", proxy);
    }

    // Set the actual funder/proxy address from Polymarket UI
    // sig_type: 1 = PolyProxy, 2 = PolyGnosisSafe
    let funder = std::env::var("POLYMARKET_FUNDER")
        .unwrap_or_else(|_| "0x2884bBb0F04ADca41e7F21A9b18CE43345223E06".to_string());
    let sig_type: u8 = std::env::var("POLYMARKET_SIG_TYPE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2); // Default to PolyGnosisSafe

    info!("Setting funder address: {} (sig_type={})", funder, sig_type);
    client.set_funder(&funder, sig_type);

    // Check if we have API credentials or need to derive them
    if let (Ok(api_key), Ok(secret), Ok(passphrase)) = (
        std::env::var("POLYMARKET_API_KEY"),
        std::env::var("POLYMARKET_SECRET"),
        std::env::var("POLYMARKET_PASSPHRASE"),
    ) {
        let api_creds = polyfill_rs::ApiCredentials {
            api_key,
            secret,
            passphrase,
        };
        client.set_api_creds(api_creds);
        info!("Using provided API credentials");
    } else {
        // Derive API credentials
        info!("Deriving API credentials...");
        let api_creds = client
            .create_or_derive_api_key(None)
            .await
            .map_err(|e| format!("Failed to derive API key: {}", e))?;
        client.set_api_creds(api_creds);
        info!("API credentials derived successfully");
    }

    Ok(client)
}

/// Test maker and taker order submission
async fn test_order_submission(client: &ClobClient, buy: &MarketOrderArgs) -> Result<()> {
    info!("Testing order submission on Greenland market...");

    // Get order book to find current prices
    let order_book = client.get_order_book(GREENLAND_YES_TOKEN).await?;

    let Some(best_ask) = order_book.asks.iter().min_by_key(|ask| ask.price) else {
        warn!("No asks in order book, skipping taker order test");
        return Ok(());
    };
    let best_bid = order_book.bids.first();

    info!(
        "  Order book: best_ask={}, best_bid={:?}",
        best_ask.price,
        best_bid.map(|b| b.price)
    );

    let market = client
        .get_sampling_markets(None)
        .await?
        .data
        .into_iter()
        .find(|market| {
            market
                .tokens
                .iter()
                .any(|token| token.token_id == GREENLAND_YES_TOKEN)
        })
        .ok_or_else(|| polyfill_rs::PolyfillError::validation("Greenland market not found"))?;
    let market_info = client.get_clob_market_info(&market.condition_id).await?;
    let mut options = market_info.order_options(&market.condition_id, GREENLAND_YES_TOKEN)?;
    options.minimum_market_buy_cash = Some(buy.amount);
    let tick_size = market_info.minimum_tick_size;
    info!("  Tick size: {}", tick_size);
    let min_size = market_info.minimum_order_size;

    // Test 1: Maker order (passive, resting on book)
    info!("\n  [Test 1] Maker Order");

    // Place order well below best ask to ensure it rests
    let maker_price = if let Some(bid) = best_bid {
        bid.price
    } else {
        best_ask.price - tick_size * dec!(10)
    };

    let maker_order_args = OrderArgs::new(GREENLAND_YES_TOKEN, maker_price, min_size, Side::BUY);

    match client.create_order(&maker_order_args, 0, &options).await {
        Ok(signed_order) => {
            info!("    Created maker order: salt={}", signed_order.order.salt);

            match client.post_order(signed_order.order, OrderType::GTC).await {
                Ok(result) => {
                    if let Some(order_id) = result.get("orderID").and_then(|v| v.as_str()) {
                        info!("    Maker order posted: {}", order_id);

                        // Cancel the order immediately
                        match client.cancel(order_id).await {
                            Ok(_) => info!("    Maker order cancelled"),
                            Err(e) => warn!("    Failed to cancel: {}", e),
                        }
                    } else {
                        info!("    Maker order result: {:?}", result);
                    }
                },
                Err(e) => {
                    error!("    Failed to post maker order: {}", e);
                    return Err(e);
                },
            }
        },
        Err(e) => {
            error!("    Failed to create maker order: {}", e);
            return Err(e);
        },
    }

    // Test 2: Taker order (crossing, taking liquidity)
    info!("\n  [Test 2] Taker Order");

    let estimated_fee = calculate_taker_fee(buy.amount, best_ask.price, &market_info.fee_details);
    info!(
        "    Displayed ask: {}, estimated fee at ask: {}, maximum signed USD/share: {}",
        best_ask.price, estimated_fee, buy.max_price
    );

    match client.create_market_order(buy, &options).await {
        Ok(signed_order) => {
            info!("    Created taker order: salt={}", signed_order.order.salt);

            // For taker orders, use FOK (Fill-or-Kill) to ensure immediate execution
            match client.post_order(signed_order.order, OrderType::FOK).await {
                Ok(result) => {
                    if let Some(order_id) = result.get("orderID").and_then(|v| v.as_str()) {
                        let status = result
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        info!("    Taker order result: id={}, status={}", order_id, status);
                    } else {
                        info!("    Taker order result: {:?}", result);
                    }
                },
                Err(e) => {
                    // FOK orders may be rejected if liquidity insufficient
                    warn!("    Taker order not executed: {}", e);
                    warn!("    This may be expected if liquidity is insufficient for FOK");
                },
            }
        },
        Err(e) => {
            error!("    Failed to create taker order: {}", e);
            return Err(e);
        },
    }

    info!("\nOrder submission tests completed!");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use alloy_signer_local::PrivateKeySigner;
    use polyfill_rs::{orders::OrderBuilder, OrderOptions, OrderProtocol};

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
        let builder = OrderBuilder::new(signer, None, None);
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
        assert!(sign("0.52001").is_ok());
    }
}
