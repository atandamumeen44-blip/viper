# Sharklet v0.4 – Polygon multi-pair flash arb

## Features
- Path-aware FlashArb (any USDC pair via 6-param encoding)
- Multi-pair scan: USDC/WETH, USDC/WMATIC, USDC/USDT, USDC/DAI, USDC/WBTC
- Full fee model + size optimizer (max net $)
- $100M loan **ceiling** (Aave + pool depth still gate size)
- 5% profit → POL gas reinvest on-chain
- Risk circuit breaker + daily loss limits
- Dashboard, CSV export, alerts, dry-run

## Railway
1. Root = this folder (Dockerfile present)
2. Set vars from `.env.example`
3. `DRY_RUN=true` first
4. Deploy `contracts/FlashArb.sol` on Polygon (empty constructor)
5. Set `CONTRACT_ADDRESS`, fund POL ($2–5+)

## Remix
- Compiler 0.8.19+
- Constructor: **none**
- Deployer wallet = bot `PRIVATE_KEY`
