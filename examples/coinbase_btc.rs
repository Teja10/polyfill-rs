//! Test script for Coinbase BTC-USD orderbook streaming
//!
//! Run with: cargo run --example coinbase_btc

use futures::StreamExt;
use polyfill_rs::coinbase::{CoinbaseStream, Message};
use std::time::Instant;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();

    println!("Connecting to Coinbase WebSocket...");

    // Reads return the best 50 levels per side.
    let mut stream = CoinbaseStream::new(vec!["BTC-USD".to_string()]).with_max_depth(50);

    stream.connect().await?;
    stream.subscribe_batch().await?;

    println!("Subscribed to BTC-USD level2_batch channel (50ms batches)");
    println!("Waiting for orderbook data...\n");

    let start = Instant::now();
    let mut update_count = 0u64;
    let mut gap_count = 0u64;
    let mut last_print = Instant::now();

    while let Some(result) = stream.next().await {
        match result {
            Ok(Message::Snapshot(snapshot)) => {
                println!(
                    "Received snapshot: {} bids, {} asks",
                    snapshot.bids.len(),
                    snapshot.asks.len()
                );
            },
            Ok(Message::L2Update(_)) => {
                update_count += 1;

                // Print orderbook state every second
                if last_print.elapsed().as_secs() >= 1 {
                    let quote = stream
                        .book("BTC-USD")
                        .and_then(|book| book.best_bid().zip(book.best_ask()));
                    if let Some((bid, ask)) = quote {
                        let spread = ask.price - bid.price;
                        let spread_bps = (spread / bid.price) * rust_decimal::Decimal::from(10000);

                        println!(
                            "BTC-USD | Bid: ${:.2} ({:.4}) | Ask: ${:.2} ({:.4}) | Spread: ${:.2} ({:.1} bps) | Updates: {} | Rate: {:.0}/s",
                            bid.price,
                            bid.size,
                            ask.price,
                            ask.size,
                            spread,
                            spread_bps,
                            update_count,
                            update_count as f64 / start.elapsed().as_secs_f64()
                        );
                    }
                    last_print = Instant::now();
                }
            },
            Ok(Message::Subscriptions(subs)) => {
                println!("Confirmed subscriptions: {:?}", subs.channels);
            },
            Ok(Message::Match(m)) => {
                println!(
                    "Trade: {} {} @ {} ({})",
                    m.side, m.size, m.price, m.trade_id
                );
            },
            // The stream returns a server rejection as an `Err`, never as `Message::Error`.
            Ok(Message::Heartbeat(_) | Message::Error(_)) => {},
            // Record the gap and poll again: the stream reconnects by itself, and returns
            // `None` once it has given up.
            Err(e) => {
                gap_count += 1;
                eprintln!("Feed gap: {}", e);
            },
        }

        // Run for 10 seconds then exit
        if start.elapsed().as_secs() >= 10 {
            println!("\n10 seconds elapsed, disconnecting...");
            break;
        }
    }

    let stats = stream.get_stats();
    println!("\nFinal Statistics:");
    println!("  Messages received: {}", stats.messages_received);
    println!("  Messages sent: {}", stats.messages_sent);
    println!("  Errors: {}", stats.errors);
    println!("  Gaps: {}", gap_count);
    println!("  Reconnects: {}", stats.reconnect_count);
    println!("  Total updates: {}", update_count);
    println!(
        "  Average rate: {:.1} updates/sec",
        update_count as f64 / start.elapsed().as_secs_f64()
    );

    Ok(())
}
