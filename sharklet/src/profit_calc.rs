// src/profit_calc.rs
// Full cost model (flash + dual swap fees + gas + impact + safety)
// + size-sweep optimizer: pick loan size that maximizes predicted net USD.

use crate::scanner::Opportunity;
use tracing::debug;

#[derive(Debug, Clone)]
pub struct CostModel {
    pub flash_fee_bps: f64,
    pub swap_fee_bps_per_leg: f64,
    pub gas_cost_usd: f64,
    pub safety_margin_usd: f64,
}

impl Default for CostModel {
    fn default() -> Self {
        Self {
            flash_fee_bps: env_f64("FLASH_FEE_BPS", 9.0),
            swap_fee_bps_per_leg: env_f64("SWAP_FEE_BPS_PER_LEG", 30.0),
            gas_cost_usd: 0.05,
            safety_margin_usd: env_f64("SAFETY_MARGIN_USD", 0.30),
        }
    }
}

fn env_f64(key: &str, default: f64) -> f64 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct AdaptiveProfitTiers {
    pub wallet_ceiling_usd: f64,
    pub min_profit_usd: f64,
}

pub fn default_tiers() -> Vec<AdaptiveProfitTiers> {
    vec![
        AdaptiveProfitTiers {
            wallet_ceiling_usd: 100.0,
            min_profit_usd: 0.50,
        },
        AdaptiveProfitTiers {
            wallet_ceiling_usd: 500.0,
            min_profit_usd: 1.0,
        },
        AdaptiveProfitTiers {
            wallet_ceiling_usd: 2_000.0,
            min_profit_usd: 2.0,
        },
        AdaptiveProfitTiers {
            wallet_ceiling_usd: 10_000.0,
            min_profit_usd: 3.0,
        },
        AdaptiveProfitTiers {
            wallet_ceiling_usd: f64::INFINITY,
            min_profit_usd: 5.0,
        },
    ]
}

pub fn adaptive_min_profit(wallet_balance_usd: f64, tiers: &[AdaptiveProfitTiers]) -> f64 {
    let env_floor = env_f64("MIN_NET_PROFIT_USD", 0.0);
    let tier = tiers
        .iter()
        .find(|t| wallet_balance_usd <= t.wallet_ceiling_usd)
        .map(|t| t.min_profit_usd)
        .unwrap_or(5.0);
    tier.max(env_floor)
}

#[derive(Debug, Clone)]
pub struct SizedTrade {
    pub size_usd: f64,
    pub gross_profit_usd: f64,
    pub net_profit_usd: f64,
    pub slippage_cost_usd: f64,
    pub swap_fee_usd: f64,
    pub flash_fee_usd: f64,
    pub expected_token1_out: Option<u128>,
}

#[derive(Debug, Clone)]
pub enum ProfitDecision {
    Go(SizedTrade),
    NoGo {
        reason: String,
        best_net_profit_usd: f64,
    },
}

fn evaluate_size(opp: &Opportunity, costs: &CostModel, size: f64) -> SizedTrade {
    let spread_frac = (opp.spread_pct / 100.0).max(0.0);
    let shallow = opp.buy_pool_depth.min(opp.sell_pool_depth).max(1.0);

    let gross = size * spread_frac;
    let flash_fee = size * (costs.flash_fee_bps / 10_000.0);
    let swap_fee = size * (costs.swap_fee_bps_per_leg * 2.0 / 10_000.0);
    let slippage = (size * size) / (2.0 * shallow);
    let net = gross - flash_fee - swap_fee - costs.gas_cost_usd - slippage - costs.safety_margin_usd;

    SizedTrade {
        size_usd: size,
        gross_profit_usd: gross,
        net_profit_usd: net,
        slippage_cost_usd: slippage,
        swap_fee_usd: swap_fee,
        flash_fee_usd: flash_fee,
        expected_token1_out: None,
    }
}

/// Size sweep: maximize predicted net USD under depth / risk / env caps.
pub fn size_and_evaluate(
    opp: &Opportunity,
    costs: &CostModel,
    max_trade_size_usd: f64,
    wallet_balance_usd: f64,
    tiers: &[AdaptiveProfitTiers],
) -> ProfitDecision {
    let spread_frac = opp.spread_pct / 100.0;
    if spread_frac <= 0.0 {
        return ProfitDecision::NoGo {
            reason: "non-positive spread".into(),
            best_net_profit_usd: 0.0,
        };
    }

    let shallow = opp.buy_pool_depth.min(opp.sell_pool_depth).max(1.0);
    let hard_cap = env_f64("MAX_FLASH_LOAN_USD", max_trade_size_usd).min(max_trade_size_usd);
    let max_size = hard_cap.min(shallow * 0.25).max(0.0);

    if max_size < 50.0 {
        return ProfitDecision::NoGo {
            reason: format!("max size ${:.0} too small (depth/caps)", max_size),
            best_net_profit_usd: 0.0,
        };
    }

    let min_required = adaptive_min_profit(wallet_balance_usd, tiers);

    let mut best: Option<SizedTrade> = None;
    let steps = 12u32;
    for i in 1..=steps {
        let frac = i as f64 / steps as f64;
        let size = (max_size * frac).max(100.0);
        if size > max_size + 1e-9 {
            continue;
        }
        let candidate = evaluate_size(opp, costs, size);
        if best
            .as_ref()
            .map(|b| candidate.net_profit_usd > b.net_profit_usd)
            .unwrap_or(true)
        {
            best = Some(candidate);
        }
    }

    let heuristic = (spread_frac * shallow).min(max_size);
    if heuristic >= 50.0 {
        let h = evaluate_size(opp, costs, heuristic);
        if best
            .as_ref()
            .map(|b| h.net_profit_usd > b.net_profit_usd)
            .unwrap_or(true)
        {
            best = Some(h);
        }
    }

    let Some(best) = best else {
        return ProfitDecision::NoGo {
            reason: "no viable size".into(),
            best_net_profit_usd: 0.0,
        };
    };

    debug!(
        "Size sweep {}: size=${:.0} net=${:.4} min=${:.2} swap=${:.4} flash=${:.4}",
        opp.label,
        best.size_usd,
        best.net_profit_usd,
        min_required,
        best.swap_fee_usd,
        best.flash_fee_usd
    );

    if best.net_profit_usd < min_required {
        return ProfitDecision::NoGo {
            reason: format!(
                "best net ${:.4} < required ${:.2} (after fees+gas+impact)",
                best.net_profit_usd, min_required
            ),
            best_net_profit_usd: best.net_profit_usd,
        };
    }

    ProfitDecision::Go(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethers::types::Address;

    fn dummy_opp(spread_pct: f64, depth: f64) -> Opportunity {
        Opportunity {
            label: "USDC/WETH".into(),
            buy_dex: "quickswap".into(),
            sell_dex: "sushiswap".into(),
            buy_price: 1.0,
            sell_price: 1.0 + spread_pct / 100.0,
            spread_pct,
            buy_pool_depth: depth,
            sell_pool_depth: depth,
            token0: Address::zero(),
            token1: Address::zero(),
            block_number: None,
        }
    }

    #[test]
    fn thin_spread_rejected_after_fees() {
        let opp = dummy_opp(0.30, 500_000.0);
        let costs = CostModel {
            flash_fee_bps: 9.0,
            swap_fee_bps_per_leg: 30.0,
            gas_cost_usd: 0.05,
            safety_margin_usd: 0.30,
        };
        let d = size_and_evaluate(&opp, &costs, 50_000.0, 50.0, &default_tiers());
        assert!(matches!(d, ProfitDecision::NoGo { .. }));
    }

    #[test]
    fn fat_spread_can_pass() {
        let opp = dummy_opp(1.5, 500_000.0);
        let costs = CostModel {
            flash_fee_bps: 9.0,
            swap_fee_bps_per_leg: 30.0,
            gas_cost_usd: 0.05,
            safety_margin_usd: 0.30,
        };
        let d = size_and_evaluate(&opp, &costs, 50_000.0, 50.0, &default_tiers());
        assert!(matches!(d, ProfitDecision::Go(_)));
    }
}
