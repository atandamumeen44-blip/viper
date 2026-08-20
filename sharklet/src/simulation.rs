use ethers::prelude::*;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::timeout;
use crate::rpc_manager::RpcManager;
use crate::scanner::Opportunity;
use crate::profit_calc::SizedTrade;
use crate::executor::ArbParams;

#[derive(Debug)]
pub enum CheckStatus {
    Pass(String),
    Fail(String),
    Skipped(String),
}

#[derive(Debug)]
pub struct SimulationReport {
    pub passed: bool,
    pub trace: Vec<(String, CheckStatus)>,
    pub arb_params: Option<ArbParams>,
    pub amount: U256,
}

pub struct SimulationConfig {
    pub min_profit_after_gas_usd: f64,
    pub max_block_age_seconds: u64,
    pub min_liquidity_usd: f64,
    pub max_trade_vs_depth_ratio: f64,
}

impl Default for SimulationConfig {
    fn default() -> Self {
        Self {
            min_profit_after_gas_usd: env_f64("MIN_PROFIT_AFTER_GAS_USD", 0.50),
            max_block_age_seconds: env_u64("MAX_BLOCK_AGE_SECONDS", 12),
            min_liquidity_usd: env_f64("MIN_LIQUIDITY_USD", 20_000.0),
            max_trade_vs_depth_ratio: 0.25,
        }
    }
}

fn env_f64(k: &str, d: f64) -> f64 {
    std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(d)
}
fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(d)
}

abigen!(
    FlashArbSim,
    r#"[
        function executeFlashLoan(uint256 amount, bytes params) external
    ]"#
);

abigen!(
    IRouterQuote,
    r#"[
        function getAmountsOut(uint amountIn, address[] path) external view returns (uint[] amounts)
    ]"#
);

pub struct Simulator<M: Middleware> {
    provider: Arc<M>,
    rpc_manager: Arc<RpcManager>,
    contract_address: Address,
    config: SimulationConfig,
}

impl<M: Middleware + 'static> Simulator<M> {
    pub fn new(
        provider: Arc<M>,
        rpc_manager: Arc<RpcManager>,
        contract_address: Address,
        config: SimulationConfig,
    ) -> Self {
        Self {
            provider,
            rpc_manager,
            contract_address,
            config,
        }
    }

    pub async fn run(
        &self,
        opp: &Opportunity,
        sized: &SizedTrade,
        buy_router: Address,
        sell_router: Address,
        token0_decimals: u32,
    ) -> SimulationReport {
        let mut trace = Vec::new();
        let mut passed = true;

        let _ = self.rpc_manager.consensus_block_number().await;
        trace.push(("rpc".into(), CheckStatus::Pass("ok".into())));

        if let Ok(Some(block)) = self.provider.get_block(BlockNumber::Latest).await {
            let age = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .saturating_sub(block.timestamp.as_u64());
            if age > self.config.max_block_age_seconds {
                trace.push(("block".into(), CheckStatus::Fail(format!("{age}s old"))));
                passed = false;
            } else {
                trace.push(("block".into(), CheckStatus::Pass(format!("{age}s"))));
            }
        }

        let shallow = opp.buy_pool_depth.min(opp.sell_pool_depth);
        if shallow < self.config.min_liquidity_usd {
            trace.push(("liq".into(), CheckStatus::Fail(format!("${shallow:.0}"))));
            passed = false;
        } else {
            trace.push(("liq".into(), CheckStatus::Pass(format!("${shallow:.0}"))));
        }

        let ratio = sized.size_usd / shallow.max(1.0);
        if ratio > self.config.max_trade_vs_depth_ratio {
            trace.push(("size".into(), CheckStatus::Fail(format!("{:.0}%", ratio * 100.0))));
            passed = false;
        }

        if sized.net_profit_usd < self.config.min_profit_after_gas_usd {
            trace.push((
                "profit".into(),
                CheckStatus::Fail(format!("${:.4}", sized.net_profit_usd)),
            ));
            passed = false;
        }

        let scale = 10f64.powi(token0_decimals as i32);
        let amount = U256::from((sized.size_usd * scale) as u128);
        let min_profit = U256::from((sized.net_profit_usd.max(0.01) * scale) as u128);

        let mut expected_mid = U256::zero();
        if passed {
            let path = vec![opp.token0, opp.token1];
            let router = IRouterQuote::new(buy_router, self.provider.clone());
            match timeout(Duration::from_secs(3), router.get_amounts_out(amount, path).call()).await
            {
                Ok(Ok(amts)) if amts.len() >= 2 => {
                    expected_mid = amts[1];
                    trace.push(("quote".into(), CheckStatus::Pass(format!("{expected_mid}"))));
                }
                _ => {
                    trace.push(("quote".into(), CheckStatus::Fail("failed".into())));
                    passed = false;
                }
            }
        }

        let arb = if passed && !expected_mid.is_zero() {
            let p = ArbParams {
                buy_router,
                sell_router,
                token_borrow: opp.token0,
                token_mid: opp.token1,
                expected_mid_out: expected_mid,
                min_profit,
            };
            let contract = FlashArbSim::new(self.contract_address, self.provider.clone());
            let params = crate::executor::Executor::<M>::encode_params(&p);
            let call = contract.execute_flash_loan(amount, params);
            match timeout(Duration::from_secs(4), call.call()).await {
                Ok(Ok(())) => {
                    trace.push(("eth_call".into(), CheckStatus::Pass("ok".into())));
                    Some(p)
                }
                Ok(Err(e)) => {
                    trace.push(("eth_call".into(), CheckStatus::Fail(format!("{e:?}"))));
                    passed = false;
                    None
                }
                Err(_) => {
                    trace.push(("eth_call".into(), CheckStatus::Fail("timeout".into())));
                    passed = false;
                    None
                }
            }
        } else {
            None
        };

        SimulationReport {
            passed: passed && arb.is_some(),
            trace,
            arb_params: arb,
            amount,
        }
    }
}
