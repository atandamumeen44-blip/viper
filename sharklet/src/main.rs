//! Sharklet v0.4 – Polygon flash‑loan arb
//! Path‑aware multi‑pair + 5% on‑chain gas reinvest + full risk/sim/dashboard loop

mod scanner;
mod risk_engine;
mod profit_calc;
mod rpc_manager;
mod executor;
mod logger;
mod simulation;
mod dex_registry;
mod price_oracle;
mod gas_manager;
mod api;
mod cooldown;
mod alerts;
mod live_state;
mod gas_reinvest;

use ethers::prelude::*;
use ethers::signers::LocalWallet;
use risk_engine::{RiskEngine, RiskDecision};
use profit_calc::{CostModel, ProfitDecision, default_tiers, size_and_evaluate};
use rpc_manager::RpcManager;
use scanner::Scanner;
use executor::Executor;
use gas_manager::GasManager;
use cooldown::CooldownMap;
use live_state::{LiveOpp, SharedLive};

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{info, warn, error};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("sharklet=info".parse()?),
        )
        .with_target(true)
        .json()
        .init();

    info!("Sharklet v0.4 starting (path‑aware + gas reinvest)");
    dotenvy::dotenv().ok();

    // ---- env ----
    let private_key = std::env::var("PRIVATE_KEY").expect("PRIVATE_KEY required");
    let rpc_urls: Vec<String> = std::env::var("RPC_URLS")
        .expect("RPC_URLS required")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if rpc_urls.is_empty() {
        panic!("RPC_URLS is empty");
    }
    let contract_address: Address = std::env::var("CONTRACT_ADDRESS")
        .expect("CONTRACT_ADDRESS required")
        .parse()?;
    let chain_id: u64 = std::env::var("CHAIN_ID")
        .unwrap_or_else(|_| "137".into())
        .parse()?;

    let scan_interval_ms: u64 = env_u64("SCAN_INTERVAL_MS", 400);
    let max_repeats: u32 = env_u64("MAX_REPEATS", 20) as u32;
    let dry_run = env_bool("DRY_RUN", true);

    // ---- providers ----
    let wallet: LocalWallet = private_key.parse::<LocalWallet>()?.with_chain_id(chain_id);
    let rpc_manager = Arc::new(RpcManager::new(rpc_urls)?);
    rpc_manager.start_health_checks();
    let read_provider = rpc_manager.best().await;
    let signer_provider = Arc::new(SignerMiddleware::new(
        (*read_provider).clone(),
        wallet.clone(),
    ));

    // ---- core services ----
    let gas_reinvestor = gas_reinvest::GasReinvestor::new(signer_provider.clone());
    let risk_engine = RwLock::new(RiskEngine::from_toml("config/bot.toml"));

    let mut executor = Executor::new(
        contract_address,
        wallet.clone(),
        signer_provider.clone(),
        read_provider.clone(),
    );
    executor.sync_nonce().await?;
    let executor = RwLock::new(executor);

    let simulator = Arc::new(simulation::Simulator::new(
        read_provider.clone(),
        rpc_manager.clone(),
        contract_address,
        simulation::SimulationConfig::default(),
    ));

    let db_path = std::env::var("DB_PATH").unwrap_or_else(|_| "/tmp/sharklet.db".into());
    let db = Arc::new(logger::Logger::open(&db_path)?);

    let gas_manager = RwLock::new(GasManager::new(wallet.address(), read_provider.clone()));
    let oracle = Arc::new(price_oracle::PriceOracle::from_chain_config(
        read_provider.clone(),
        chain_id,
    ));
    let fallback_price: f64 = std::env::var("MATIC_USD_PRICE_HINT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.55);

    // Multi‑pair resolve
    let pairs = dex_registry::resolve_all_pools(
        read_provider.clone(),
        &dex_registry::known_dexes(),
        &dex_registry::token_pairs(),
    )
    .await;
    info!(n = pairs.len(), "pools resolved");

    let scanner = Arc::new(Scanner::new(read_provider.clone(), pairs, 6, 18));
    let cooldowns = Arc::new(RwLock::new(CooldownMap::new()));
    let live: SharedLive = live_state::new_shared();

    info!(
        chain_id,
        scan_interval_ms,
        max_repeats,
        dry_run,
        "Sharklet configured"
    );

    // ---- API ----
    let app_state = Arc::new(api::AppState {
        health: true,
        dry_run,
        live: live.clone(),
    });
    tokio::spawn(api::start_server(
        app_state,
        db.clone(),
        rpc_manager.clone(),
    ));

    // ---- graceful shutdown ----
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = shutdown_tx.send(true);
    });

    // ---- main loop ----
    loop {
        if *shutdown_rx.borrow() {
            info!("shutdown signal – exiting");
            break;
        }

        let pol_usd = oracle.price_usd(fallback_price, 3600).await;
        let wallet_balance_usd = {
            let mut g = gas_manager.write().await;
            g.update_balance(pol_usd).await
        };
        {
            let mut snap = live.write().await;
            snap.wallet_usd = wallet_balance_usd;
        }

        let mut opportunities = scanner.scan().await;
        opportunities.sort_by(|a, b| {
            let sa = a.spread_pct * a.buy_pool_depth.min(a.sell_pool_depth);
            let sb = b.spread_pct * b.buy_pool_depth.min(b.sell_pool_depth);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });

        // Publish to dashboard
        {
            let mut snap = live.write().await;
            snap.opportunities = opportunities
                .iter()
                .take(12)
                .map(|o| LiveOpp {
                    pair: o.label.clone(),
                    buy_dex: o.buy_dex.clone(),
                    sell_dex: o.sell_dex.clone(),
                    spread_pct: o.spread_pct,
                    predicted_net_usd: 0.0,
                    size_usd: 0.0,
                    status: "scanning".into(),
                })
                .collect();
        }

        if opportunities.is_empty() {
            info!("no opportunities");
            sleep(Duration::from_millis(scan_interval_ms)).await;
            continue;
        }

        let opportunities: Vec<_> = {
            let cd = cooldowns.read().await;
            opportunities
                .into_iter()
                .filter(|o| !cd.is_cooling(&o.label))
                .collect()
        };
        if opportunities.is_empty() {
            sleep(Duration::from_millis(scan_interval_ms)).await;
            continue;
        }

        let best = opportunities[0].clone();
        info!(
            pair = %best.label,
            spread = best.spread_pct,
            buy = %best.buy_dex,
            sell = %best.sell_dex,
            depth = best.buy_pool_depth.min(best.sell_pool_depth),
            "best opportunity"
        );

        // ---- Get token0 decimals from the scanner’s pair (not hardcoded) ----
        let token0_decimals = scanner
            .pairs
            .iter()
            .find(|p| p.label == best.label)
            .map(|p| p.token0_decimals)
            .unwrap_or(6);

        // ---- Estimate gas roughly for the initial size decision ----
        // Use a safe default; the actual gas will be re‑estimated after simulation.
        let rough_gas_units = 450_000;
        let gas_price_wei = read_provider.get_gas_price().await.unwrap_or_default();
        let live_gas_cost_usd =
            (gas_price_wei.as_u128() as f64 * rough_gas_units as f64 / 1e18) * pol_usd;

        let mut cost_model = CostModel::default();
        cost_model.gas_cost_usd = live_gas_cost_usd.max(0.001);

        let max_trade = risk_engine.read().await.limits.max_trade_size_usd;
        let decision = size_and_evaluate(
            &best,
            &cost_model,
            max_trade,
            wallet_balance_usd,
            &default_tiers(),
        );

        let sized = match decision {
            ProfitDecision::Go(s) => s,
            ProfitDecision::NoGo {
                reason,
                best_net_profit_usd,
            } => {
                info!(
                    pair = %best.label,
                    reason = %reason,
                    net = best_net_profit_usd,
                    "skipped"
                );
                {
                    let mut snap = live.write().await;
                    if let Some(o) = snap.opportunities.first_mut() {
                        o.status = format!("skipped: {}", reason);
                        o.predicted_net_usd = best_net_profit_usd;
                    }
                }
                log_trade(
                    &db,
                    &best,
                    None,
                    live_gas_cost_usd,
                    "skipped",
                    Some(&reason),
                    None,
                    Some(best_net_profit_usd),
                )
                .await;
                sleep(Duration::from_millis(scan_interval_ms.min(500))).await;
                continue;
            }
        };

        {
            let mut snap = live.write().await;
            if let Some(o) = snap.opportunities.first_mut() {
                o.predicted_net_usd = sized.net_profit_usd;
                o.size_usd = sized.size_usd;
                o.status = "sized".into();
            }
        }

        let rpc_confidence = rpc_manager
            .scoreboard()
            .await
            .iter()
            .map(|s| s.success_rate)
            .fold(0.0_f64, f64::max);

        {
            let mut risk = risk_engine.write().await;
            match risk.evaluate(
                sized.size_usd,
                sized.size_usd,
                wallet_balance_usd,
                rpc_confidence,
            ) {
                RiskDecision::Reject(reason) => {
                    warn!(pair = %best.label, reason = %reason, "risk rejected");
                    log_trade(
                        &db,
                        &best,
                        Some(sized.size_usd),
                        live_gas_cost_usd,
                        "rejected",
                        Some(&reason),
                        None,
                        None,
                    )
                    .await;
                    sleep(Duration::from_millis(500)).await;
                    continue;
                }
                RiskDecision::Paused => {
                    warn!("circuit breaker paused");
                    live.write().await.circuit_paused = true;
                    alerts::notify("Sharklet circuit breaker PAUSED").await;
                    sleep(Duration::from_secs(30)).await;
                    continue;
                }
                RiskDecision::Approve => {
                    live.write().await.circuit_paused = false;
                }
            }
        }

        let buy_router = match dex_registry::router_for_name(&best.buy_dex) {
            Some(a) => a,
            None => {
                warn!(dex = %best.buy_dex, "unknown buy router");
                continue;
            }
        };
        let sell_router = match dex_registry::router_for_name(&best.sell_dex) {
            Some(a) => a,
            None => {
                warn!(dex = %best.sell_dex, "unknown sell router");
                continue;
            }
        };

        // ---- Simulation ----
        let sim_report = simulator
            .run(
                &best,
                &sized,
                buy_router,
                sell_router,
                token0_decimals,
            )
            .await;

        for (label, status) in &sim_report.trace {
            info!(%label, ?status, "sim");
        }

        if !sim_report.passed {
            warn!(pair = %best.label, "simulation rejected");
            cooldowns.write().await.record_fail(&best.label);
            log_trade(
                &db,
                &best,
                Some(sized.size_usd),
                live_gas_cost_usd,
                "sim_rejected",
                Some("sim"),
                None,
                Some(sized.net_profit_usd),
            )
            .await;
            sleep(Duration::from_millis(500)).await;
            continue;
        }

        let arb_params = match sim_report.arb_params {
            Some(p) => p,
            None => continue,
        };
        let amount = sim_report.amount;

        // ---- 🔥 CRITICAL FIX: Estimate gas accurately using the real tx ----
        let (executor_guard, gas_cost_usd) = {
            let exec = executor.read().await;
            let gas_est = exec
                .estimate_gas(amount, &arb_params)
                .await
                .unwrap_or(U256::from(450_000));
            let gas_price_wei = read_provider.get_gas_price().await.unwrap_or_default();
            let gas_cost = (gas_price_wei.as_u128() as f64 * gas_est.as_u128() as f64 / 1e18) * pol_usd;
            (exec, gas_cost.max(0.001))
        };
        drop(executor_guard);

        // Re‑evaluate profit with accurate gas cost
        let real_gas_cost_usd = gas_cost_usd;
        let mut cost_model_real = CostModel::default();
        cost_model_real.gas_cost_usd = real_gas_cost_usd;
        let real_decision = size_and_evaluate(
            &best,
            &cost_model_real,
            max_trade,
            wallet_balance_usd,
            &default_tiers(),
        );

        let real_sized = match real_decision {
            ProfitDecision::Go(s) => s,
            ProfitDecision::NoGo { reason, .. } => {
                warn!(
                    pair = %best.label,
                    reason = %reason,
                    "gas cost re‑evaluation rejected"
                );
                log_trade(
                    &db,
                    &best,
                    Some(sized.size_usd),
                    real_gas_cost_usd,
                    "rejected_after_gas",
                    Some(&reason),
                    None,
                    None,
                )
                .await;
                sleep(Duration::from_millis(500)).await;
                continue;
            }
        };

        if dry_run {
            info!(
                pair = %best.label,
                size = real_sized.size_usd,
                net = real_sized.net_profit_usd,
                gas_usd = real_gas_cost_usd,
                "DRY_RUN – would execute (path‑aware)"
            );
            log_trade(
                &db,
                &best,
                Some(real_sized.size_usd),
                real_gas_cost_usd,
                "dry_run",
                None,
                None,
                Some(real_sized.net_profit_usd),
            )
            .await;
            sleep(Duration::from_millis(scan_interval_ms)).await;
            continue;
        }

        // Re‑fire: re‑scan pair → re‑size → re‑sim → new ArbParams
        let scanner_c = scanner.clone();
        let cost_c = cost_model_real.clone();
        let sim_c = simulator.clone();
        let pair_label = best.label.clone();
        let max_trade_c = max_trade;
        let wallet_c = wallet_balance_usd;
        let buy_r = buy_router;
        let sell_r = sell_router;
        let dec = token0_decimals;

        let next_params = move || {
            let scanner_c = scanner_c.clone();
            let cost_c = cost_c.clone();
            let sim_c = sim_c.clone();
            let pair_label = pair_label.clone();
            async move {
                let opp = scanner_c.quick_check(&pair_label).await?;
                let decision =
                    size_and_evaluate(&opp, &cost_c, max_trade_c, wallet_c, &default_tiers());
                let sized = match decision {
                    ProfitDecision::Go(s) => s,
                    ProfitDecision::NoGo { .. } => return None,
                };
                let report = sim_c
                    .run(&opp, &sized, buy_r, sell_r, dec)
                    .await;
                if !report.passed {
                    return None;
                }
                let p = report.arb_params?;
                Some((report.amount, p))
            }
        };

        let results = {
            let mut exec = executor.write().await;
            exec.execute_loop(amount, arb_params, max_repeats, pol_usd, 50.0, next_params)
                .await
        };

        {
            let mut risk = risk_engine.write().await;
            let mut gas = gas_manager.write().await;
            let mut cd = cooldowns.write().await;
            for res in &results {
                match res {
                    Ok(r) => {
                        let net = r.realized_profit_usdc - r.gas_cost_usd;
                        risk.record_result(net, r.gas_cost_usd);
                        gas.spend_gas(r.gas_cost_usd);
                        gas.add_gas(gas.calculate_gas_to_reinvest(net));
                        cd.record_success(&best.label);

                        let tx = format!("{:?}", r.tx_hash);
                        info!(
                            pair = %best.label,
                            net,
                            profit_usdc = r.realized_profit_usdc,
                            tx = %tx,
                            "EXECUTED"
                        );
                        alerts::notify(&format!(
                            "Sharklet EXECUTED {} net ${:.4} tx {}",
                            best.label, net, tx
                        ))
                        .await;

                        // 5% of realized USDC profit → POL for gas (on‑chain)
                        if r.realized_profit_usdc > 0.0 {
                            match gas_reinvestor
                                .reinvest_from_profit(r.realized_profit_usdc)
                                .await
                            {
                                Some(rtx) => info!(tx = ?rtx, "gas reinvest sent"),
                                None => info!("gas reinvest skipped (dust/disabled/balance)"),
                            }
                        }

                        log_trade(
                            &db,
                            &best,
                            Some(real_sized.size_usd),
                            r.gas_cost_usd,
                            "executed",
                            None,
                            Some(tx),
                            Some(net),
                        )
                        .await;
                    }
                    Err(e) => {
                        risk.record_result(-real_gas_cost_usd, real_gas_cost_usd);
                        gas.spend_gas(real_gas_cost_usd);
                        cd.record_fail(&best.label);
                        error!(pair = %best.label, error = %e, "execution failed");
                        alerts::notify(&format!(
                            "Sharklet FAIL {} err {}",
                            best.label, e
                        ))
                        .await;
                        log_trade(
                            &db,
                            &best,
                            Some(real_sized.size_usd),
                            real_gas_cost_usd,
                            "failed",
                            Some("execution error"),
                            None,
                            None,
                        )
                        .await;
                    }
                }
            }
        }

        sleep(Duration::from_millis(scan_interval_ms)).await;
    }
}

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(d)
}

fn env_bool(k: &str, d: bool) -> bool {
    std::env::var(k)
        .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
        .unwrap_or(d)
}

async fn log_trade(
    db: &logger::Logger,
    opp: &scanner::Opportunity,
    size: Option<f64>,
    gas_cost: f64,
    status: &str,
    reason: Option<&str>,
    tx_hash: Option<String>,
    realized: Option<f64>,
) {
    let _ = db
        .record(logger::TradeRecord {
            pair_label: opp.label.clone(),
            buy_dex: opp.buy_dex.clone(),
            sell_dex: opp.sell_dex.clone(),
            spread_pct: opp.spread_pct,
            size_usd: size.unwrap_or(0.0),
            predicted_net_usd: realized.unwrap_or(0.0),
            realized_net_usd: realized,
            gas_cost_usd: gas_cost,
            status: status.to_string(),
            reason: reason.map(|s| s.to_string()),
            tx_hash,
        })
        .await;
}