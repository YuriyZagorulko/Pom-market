//! Read a bounded number of frames from a caller-supplied market socket.
//! Tokens come from the command line. This binary does not choose a market.

use std::time::Duration;

use capture_v2::collector::{run, CollectLimit};

fn main() {
    let mut args = std::env::args().skip(1);
    let url = args.next().unwrap_or_else(|| {
        eprintln!("usage: collect <ws-url> <token-id> [token-id...]");
        std::process::exit(2);
    });
    let tokens: Vec<String> = args.collect();
    let mut limit = CollectLimit::once(5);
    limit.read_timeout = Duration::from_secs(20);
    limit.max_reconnects = 0;
    match run(&url, &tokens, &limit, |event| {
        println!(
            "event_type={} token={} price={:?} size={:?}",
            event.event_type,
            event.token_id.as_deref().unwrap_or(""),
            event.price,
            event.size
        );
    }) {
        Ok(health) => println!("{}", serde_json::to_string(&health).expect("health")),
        Err(err) => {
            eprintln!("collect failed: {err}");
            std::process::exit(1);
        }
    }
}
