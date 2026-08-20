use warp::Filter;
use std::sync::Arc;
use serde_json::json;
use crate::logger::Logger;
use crate::rpc_manager::RpcManager;
use crate::live_state::SharedLive;

pub struct AppState {
    pub health: bool,
    pub dry_run: bool,
    pub live: SharedLive,
}

pub async fn start_server(state: Arc<AppState>, db: Arc<Logger>, rpc: Arc<RpcManager>) {
    let health = warp::path("health").map(|| warp::reply::json(&json!({"status": "ok"})));

    let db1 = db.clone();
    let st1 = state.clone();
    let stats = warp::path!("api" / "stats").and_then(move || {
        let db = db1.clone();
        let state = st1.clone();
        async move {
            let summary = db.get_summary().await.unwrap_or(crate::logger::TradeSummary {
                total_profit: 0.0,
                today_profit: 0.0,
                total_trades: 0,
                successful_trades: 0,
                failed_trades: 0,
                success_rate: 0.0,
            });
            let live = state.live.read().await;
            Ok::<_, warp::Rejection>(warp::reply::json(&json!({
                "today_pnl": summary.today_profit,
                "total_pnl": summary.total_profit,
                "trades_today": summary.total_trades,
                "successful": summary.successful_trades,
                "failed": summary.failed_trades,
                "success_rate": summary.success_rate,
                "dry_run": state.dry_run,
                "wallet_usd": live.wallet_usd,
                "circuit_paused": live.circuit_paused,
                "status": if live.circuit_paused { "paused" } else if state.health { "hunting" } else { "degraded" }
            })))
        }
    });

    let db2 = db.clone();
    let trades = warp::path!("api" / "trades").and_then(move || {
        let db = db2.clone();
        async move {
            let rows = db.recent_trades(50).await.unwrap_or_default();
            let list: Vec<_> = rows.into_iter().map(|t| json!({
                "pair": t.pair_label,
                "buy_dex": t.buy_dex,
                "sell_dex": t.sell_dex,
                "spread_pct": t.spread_pct,
                "size_usd": t.size_usd,
                "net_usd": t.realized_net_usd,
                "gas_cost_usd": t.gas_cost_usd,
                "status": t.status,
                "reason": t.reason,
                "tx_hash": t.tx_hash,
            })).collect();
            Ok::<_, warp::Rejection>(warp::reply::json(&list))
        }
    });

    let st2 = state.clone();
    let opportunities = warp::path!("api" / "opportunities").and_then(move || {
        let state = st2.clone();
        async move {
            let live = state.live.read().await;
            Ok::<_, warp::Rejection>(warp::reply::json(&live.opportunities))
        }
    });

    let db3 = db.clone();
    let export = warp::path!("api" / "export" / "trades").and_then(move || {
        let db = db3.clone();
        async move {
            let rows = db.recent_trades(500).await.unwrap_or_default();
            let mut csv = String::from(
                "pair,buy_dex,sell_dex,spread_pct,size_usd,realized_net_usd,gas_cost_usd,status,reason,tx_hash\n",
            );
            for t in rows {
                csv.push_str(&format!(
                    "{},{},{},{:.6},{:.4},{},{:.6},{},{},{}\n",
                    t.pair_label,
                    t.buy_dex,
                    t.sell_dex,
                    t.spread_pct,
                    t.size_usd,
                    t.realized_net_usd.map(|v| format!("{:.6}", v)).unwrap_or_default(),
                    t.gas_cost_usd,
                    t.status,
                    t.reason.unwrap_or_default().replace(',', ';'),
                    t.tx_hash.unwrap_or_default(),
                ));
            }
            Ok::<_, warp::Rejection>(warp::reply::with_header(csv, "Content-Type", "text/csv"))
        }
    });

    let rpc1 = rpc.clone();
    let rpc_status = warp::path!("api" / "rpc").and_then(move || {
        let rpc = rpc1.clone();
        async move {
            let board = rpc.scoreboard().await;
            let list: Vec<_> = board.into_iter().map(|s| json!({
                "url": s.url,
                "latency_ms": s.ewma_latency_ms,
                "success_rate": s.success_rate,
                "consecutive_failures": s.consecutive_failures,
            })).collect();
            Ok::<_, warp::Rejection>(warp::reply::json(&list))
        }
    });

    let dashboard = warp::path::end().map(|| warp::reply::html(include_str!("dashboard.html")));

    let port: u16 = std::env::var("PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(8080);
    tracing::info!(port, "API listening");

    let routes = dashboard
        .or(health)
        .or(stats)
        .or(trades)
        .or(export)
        .or(rpc_status)
        .or(opportunities);

    warp::serve(routes).run(([0, 0, 0, 0], port)).await;
}
