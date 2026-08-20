// src/scanner.rs
//
// High-frequency arbitrage scanner optimized for paid RPCs.
// Parallel pool fetches, short cache TTL, tight timeouts.

use ethers::prelude::*;
use ethers::contract::abigen;
use futures::future::join_all;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio::time::timeout as tokio_timeout;
use tracing::{debug, warn, info};

abigen!(
    IUniswapV2Pair,
    r#"[
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast)
        function token0() external view returns (address)
        function token1() external view returns (address)
    ]"#
);

abigen!(
    IUniswapV2RouterQuote,
    r#"[
        function getAmountsOut(uint amountIn, address[] calldata path) external view returns (uint[] memory amounts)
    ]"#
);

#[derive(Debug, Clone)]
pub struct PoolQuote {
    pub dex_name: String,
    pub pool: Address,
    pub reserve_token0: u128,
    pub reserve_token1: u128,
    pub token0: Address,
    pub token1: Address,
}

#[derive(Debug, Clone)]
pub struct TrackedPair {
    pub label: String,
    pub pools: Vec<(String, Address)>,
    pub token0: Address,
    pub token1: Address,
    pub routers: Vec<(String, Address)>,
    pub token0_decimals: u32,
    pub token1_decimals: u32,
}

#[derive(Debug, Clone)]
pub struct Opportunity {
    pub label: String,
    pub buy_dex: String,
    pub sell_dex: String,
    pub buy_price: f64,
    pub sell_price: f64,
    pub spread_pct: f64,
    pub buy_pool_depth: f64,
    pub sell_pool_depth: f64,
    pub token0: Address,
    pub token1: Address,
    pub block_number: Option<u64>,
}

/// Cache entry: (dex_name, pool, quote, fetched_at)
type CacheEntry = (String, Address, PoolQuote, Instant);

pub struct Scanner<M: Middleware> {
    provider: Arc<M>,
    pairs: Vec<TrackedPair>,
    token0_decimals: u32,
    token1_decimals: u32,
    cache: Arc<RwLock<Vec<CacheEntry>>>,
    cache_ttl: Duration,
    min_spread_pct: f64,
    fetch_timeout: Duration,
}

impl<M: Middleware + 'static> Scanner<M> {
    pub fn new(
        provider: Arc<M>,
        pairs: Vec<TrackedPair>,
        token0_decimals: u32,
        token1_decimals: u32,
    ) -> Self {
        // Default 0.05% so <0.3% spreads are eligible; override with MIN_SPREAD_PCT
        let min_spread = std::env::var("MIN_SPREAD_PCT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.05);

        // Short TTL keeps prices fresh; paid RPC can handle the load
        let cache_ttl_ms = std::env::var("SCAN_CACHE_TTL_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(800);

        let fetch_timeout_ms = std::env::var("SCAN_FETCH_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1500);

        Self {
            provider,
            pairs,
            token0_decimals,
            token1_decimals,
            cache: Arc::new(RwLock::new(Vec::new())),
            cache_ttl: Duration::from_millis(cache_ttl_ms),
            min_spread_pct: min_spread,
            fetch_timeout: Duration::from_millis(fetch_timeout_ms),
        }
    }

    /// Single pool fetch (no &mut self) — used by parallel join_all.
    async fn fetch_pool_once(
        provider: Arc<M>,
        dex_name: String,
        pool_addr: Address,
        timeout_dur: Duration,
    ) -> Option<PoolQuote> {
        let pool = IUniswapV2Pair::new(pool_addr, provider);
        let fetch_future = async {
            let (reserve0, reserve1, _ts) = pool.get_reserves().call().await?;
            let token0 = pool.token_0().call().await?;
            let token1 = pool.token_1().call().await?;
            Ok::<_, ethers::contract::ContractError<M>>(PoolQuote {
                dex_name: dex_name.clone(),
                pool: pool_addr,
                reserve_token0: reserve0,
                reserve_token1: reserve1,
                token0,
                token1,
            })
        };

        match tokio_timeout(timeout_dur, fetch_future).await {
            Ok(Ok(quote)) => Some(quote),
            Ok(Err(e)) => {
                warn!("Failed to fetch {} on {}: {:?}", dex_name, pool_addr, e);
                None
            }
            Err(_) => {
                warn!("Timeout fetching {} on {}", dex_name, pool_addr);
                None
            }
        }
    }

    /// Parallel fetch of all pools for a pair, with shared cache.
    async fn fetch_all_pools(&self, pair: &TrackedPair) -> Vec<PoolQuote> {
        let now = Instant::now();
        let mut need_fetch: Vec<(String, Address)> = Vec::new();
        let mut results: Vec<PoolQuote> = Vec::new();

        {
            let cache = self.cache.read().await;
            for (dex_name, addr) in &pair.pools {
                if let Some((_, _, quote, fetched_at)) = cache
                    .iter()
                    .find(|(d, a, _, _)| d == dex_name && *a == *addr)
                {
                    if now.duration_since(*fetched_at) < self.cache_ttl {
                        debug!("cache hit for {} ({})", dex_name, addr);
                        results.push(quote.clone());
                        continue;
                    }
                }
                need_fetch.push((dex_name.clone(), *addr));
            }
        }

        if !need_fetch.is_empty() {
            let provider = self.provider.clone();
            let timeout_dur = self.fetch_timeout;
            let futs: Vec<_> = need_fetch
                .into_iter()
                .map(|(dex, addr)| {
                    let p = provider.clone();
                    async move { Self::fetch_pool_once(p, dex, addr, timeout_dur).await }
                })
                .collect();

            let fetched = join_all(futs).await;
            let mut cache = self.cache.write().await;
            for q in fetched.into_iter().flatten() {
                cache.retain(|(d, a, _, _)| !(d == &q.dex_name && *a == q.pool));
                cache.push((q.dex_name.clone(), q.pool, q.clone(), Instant::now()));
                results.push(q);
            }
            // Cap cache size to avoid unbounded growth
            if cache.len() > 64 {
                cache.drain(0..cache.len() - 64);
            }
        }

        results
    }

    fn implied_price(&self, q: &PoolQuote, d0: u32, d1: u32) -> f64 {
        let r0 = q.reserve_token0 as f64 / 10f64.powi(d0 as i32);
        let r1 = q.reserve_token1 as f64 / 10f64.powi(d1 as i32);
        if r0 == 0.0 {
            return 0.0;
        }
        r1 / r0
    }

    fn router_for_dex(&self, dex_name: &str) -> Option<Address> {
        self.pairs
            .iter()
            .find_map(|p| p.routers.iter().find(|(name, _)| name == dex_name).map(|(_, addr)| *addr))
    }

    async fn quote(&self, router: Address, amount_in: u128, path: Vec<Address>) -> Option<u128> {
        let contract = IUniswapV2RouterQuote::new(router, self.provider.clone());
        match tokio_timeout(
            self.fetch_timeout,
            contract.get_amounts_out(U256::from(amount_in), path).call(),
        )
        .await
        {
            Ok(Ok(amounts)) => amounts.last().copied().map(|a| a.as_u128()),
            _ => None,
        }
    }

    /// Scan all pairs in parallel where possible, filter by spread, validate top with routers.
    pub async fn scan(&self) -> Vec<Opportunity> {
        info!("Scanning for arbitrage opportunities (min_spread={:.3}%)...", self.min_spread_pct);

        let block_number = self.provider.get_block_number().await.ok().map(|n| n.as_u64());
        let mut raw = Vec::new();

        // Parallel per-pair pool fetch
        let pair_futs: Vec<_> = self
            .pairs
            .iter()
            .map(|pair| {
                let pair = pair.clone();
                async move {
                    let quotes = self.fetch_all_pools(&pair).await;
                    (pair, quotes)
                }
            })
            .collect();

        let pair_results = join_all(pair_futs).await;

        for (pair, quotes) in pair_results {
            if quotes.len() < 2 {
                debug!("Pair {} – only {} pools, skip", pair.label, quotes.len());
                continue;
            }
            info!("Pair: {} – fetched {} pools", pair.label, quotes.len());

            for i in 0..quotes.len() {
                for j in (i + 1)..quotes.len() {
                    let p_i = self.implied_price(&quotes[i], pair.token0_decimals, pair.token1_decimals);
                    let p_j = self.implied_price(&quotes[j], pair.token0_decimals, pair.token1_decimals);
                    if p_i <= 0.0 || p_j <= 0.0 {
                        continue;
                    }
                    let (cheap, expensive, cheap_price, exp_price) = if p_i < p_j {
                        (&quotes[i], &quotes[j], p_i, p_j)
                    } else {
                        (&quotes[j], &quotes[i], p_j, p_i)
                    };
                    let spread_pct = (exp_price - cheap_price) / cheap_price * 100.0;
                    if spread_pct < self.min_spread_pct {
                        continue;
                    }
                    info!(
                        "Spread {:.3}% between {} and {} on {}",
                        spread_pct, cheap.dex_name, expensive.dex_name, pair.label
                    );
                    raw.push(Opportunity {
                        label: pair.label.clone(),
                        buy_dex: cheap.dex_name.clone(),
                        sell_dex: expensive.dex_name.clone(),
                        buy_price: cheap_price,
                        sell_price: exp_price,
                        spread_pct,
                        buy_pool_depth: cheap.reserve_token0 as f64
                            / 10f64.powi(pair.token0_decimals as i32),
                        sell_pool_depth: expensive.reserve_token0 as f64
                            / 10f64.powi(pair.token0_decimals as i32),
                        token0: pair.token0,
                        token1: pair.token1,
                        block_number,
                    });
                }
            }
        }

        raw.sort_by(|a, b| {
            b.spread_pct
                .partial_cmp(&a.spread_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let top: Vec<Opportunity> = raw.into_iter().take(5).collect();
        let mut validated = Vec::new();

        // Validate top candidates with router round-trips (sequential is fine for 5)
        for opp in top {
            let buy_router = self.router_for_dex(&opp.buy_dex);
            let sell_router = self.router_for_dex(&opp.sell_dex);
            let (Some(buy_router), Some(sell_router)) = (buy_router, sell_router) else {
                continue;
            };

            let probe = 1_000 * 10u128.pow(pair.token0_decimals);
            let path_out = vec![opp.token0, opp.token1];
            let buy_amount = match self.quote(buy_router, probe, path_out).await {
                Some(a) => a,
                None => continue,
            };

            let path_back = vec![opp.token1, opp.token0];
            let sell_amount = match self.quote(sell_router, buy_amount, path_back).await {
                Some(a) => a,
                None => continue,
            };

            if sell_amount <= probe {
                debug!("Round-trip not profitable for {} — dropping", opp.label);
                continue;
            }

            validated.push(opp);
        }

        if validated.is_empty() {
            info!("No profitable opportunities this scan.");
        } else {
            info!("Found {} validated opportunities", validated.len());
        }

        validated
    }

    /// Fast re-check for reswap loop (uses cache heavily).
    pub async fn quick_check(&self, label: &str) -> Option<Opportunity> {
        let block_number = self.provider.get_block_number().await.ok().map(|n| n.as_u64());
        let pair = self.pairs.iter().find(|p| p.label == label)?.clone();
        if pair.pools.len() < 2 {
            return None;
        }

        let quotes = self.fetch_all_pools(&pair).await;
        if quotes.len() < 2 {
            return None;
        }

        let mut best: Option<Opportunity> = None;
        for i in 0..quotes.len() {
            for j in (i + 1)..quotes.len() {
                let p_i = self.implied_price(&quotes[i], pair.token0_decimals, pair.token1_decimals);
                let p_j = self.implied_price(&quotes[j], pair.token0_decimals, pair.token1_decimals);
                if p_i <= 0.0 || p_j <= 0.0 {
                    continue;
                }
                let (cheap, expensive, cheap_price, exp_price) = if p_i < p_j {
                    (&quotes[i], &quotes[j], p_i, p_j)
                } else {
                    (&quotes[j], &quotes[i], p_j, p_i)
                };
                let spread_pct = (exp_price - cheap_price) / cheap_price * 100.0;
                if spread_pct < self.min_spread_pct {
                    continue;
                }
                let candidate = Opportunity {
                    label: pair.label.clone(),
                    buy_dex: cheap.dex_name.clone(),
                    sell_dex: expensive.dex_name.clone(),
                    buy_price: cheap_price,
                    sell_price: exp_price,
                    spread_pct,
                    buy_pool_depth: cheap.reserve_token0 as f64
                        / 10f64.powi(pair.token0_decimals as i32),
                    sell_pool_depth: expensive.reserve_token0 as f64
                        / 10f64.powi(pair.token0_decimals as i32),
                    token0: pair.token0,
                    token1: pair.token1,
                    block_number,
                };
                if best.as_ref().map_or(true, |b| candidate.spread_pct > b.spread_pct) {
                    best = Some(candidate);
                }
            }
        }
        best
    }
}
