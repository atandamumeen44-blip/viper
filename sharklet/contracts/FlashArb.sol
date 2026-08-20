// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

/**
 * Sharklet path-aware FlashArb – Polygon
 * Params (ABI encode order):
 *   address buyRouter
 *   address sellRouter
 *   address tokenBorrow
 *   address tokenMid
 *   uint256 expectedMidOut
 *   uint256 minProfitBorrowToken
 */

interface IERC20 {
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
    function balanceOf(address account) external view returns (uint256);
}

interface IAavePool {
    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16 referralCode
    ) external;
}

interface IUniswapV2Router {
    function swapExactTokensForTokens(
        uint amountIn,
        uint amountOutMin,
        address[] calldata path,
        address to,
        uint deadline
    ) external returns (uint[] memory amounts);
    function getAmountsOut(uint amountIn, address[] calldata path)
        external view returns (uint[] memory amounts);
}

contract FlashArb {
    address public constant AAVE_POOL = 0x794a61358D6845594F94dc1DB02A252b5b4814aD;

    address public owner;
    bool public paused;

    uint256 public minProfit = 0.05 * 1e6;
    uint256 public maxSlippageBps = 50;
    // $100M ceiling (6-decimal stable units) – bot + Aave + pool depth still gate real size
    uint256 public maxLoanAmount = 100_000_000 * 1e6;

    event ArbExecuted(uint256 profit, uint256 amountIn, address tokenBorrow, address initiator);
    event RiskParamsUpdated();

    modifier onlyOwner() {
        require(msg.sender == owner, "Not owner");
        _;
    }
    modifier whenNotPaused() {
        require(!paused, "Paused");
        _;
    }

    constructor() {
        owner = msg.sender;
    }

    function executeFlashLoan(uint256 amount, bytes calldata params)
        external
        onlyOwner
        whenNotPaused
    {
        require(amount > 0 && amount <= maxLoanAmount, "Bad amount");
        (address buyRouter, address sellRouter, address tokenBorrow, address tokenMid, , ) =
            abi.decode(params, (address, address, address, address, uint256, uint256));
        require(buyRouter != address(0) && sellRouter != address(0), "bad router");
        require(tokenBorrow != address(0) && tokenMid != address(0), "bad token");
        IAavePool(AAVE_POOL).flashLoanSimple(address(this), tokenBorrow, amount, params, 0);
    }

    function executeOperation(
        address asset,
        uint256 amount,
        uint256 premium,
        address initiator,
        bytes calldata params
    ) external returns (bool) {
        require(msg.sender == AAVE_POOL, "Not Aave");
        require(initiator == address(this), "Bad initiator");

        (
            address buyRouter,
            address sellRouter,
            address tokenBorrow,
            address tokenMid,
            uint256 expectedMidOut,
            uint256 minProfitBorrow
        ) = abi.decode(params, (address, address, address, address, uint256, uint256));
        require(asset == tokenBorrow, "asset mismatch");

        uint256 midReceived = _swap(buyRouter, tokenBorrow, tokenMid, amount, expectedMidOut);
        uint256 backReceived = _swapSell(sellRouter, tokenMid, tokenBorrow, midReceived);
        return _settle(tokenBorrow, amount, premium, backReceived, minProfitBorrow, initiator);
    }

    function _swap(
        address router,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 expectedOut
    ) internal returns (uint256) {
        address[] memory path = new address[](2);
        path[0] = tokenIn;
        path[1] = tokenOut;
        uint256 minOut = expectedOut * (10000 - maxSlippageBps) / 10000;
        require(IERC20(tokenIn).approve(router, amountIn), "approve in");
        uint256[] memory result = IUniswapV2Router(router).swapExactTokensForTokens(
            amountIn, minOut, path, address(this), block.timestamp
        );
        return result[1];
    }

    function _swapSell(
        address router,
        address tokenIn,
        address tokenOut,
        uint256 amountIn
    ) internal returns (uint256) {
        address[] memory path = new address[](2);
        path[0] = tokenIn;
        path[1] = tokenOut;
        uint256[] memory expected = IUniswapV2Router(router).getAmountsOut(amountIn, path);
        uint256 minOut = expected[1] * (10000 - maxSlippageBps) / 10000;
        require(IERC20(tokenIn).approve(router, amountIn), "approve sell");
        uint256[] memory result = IUniswapV2Router(router).swapExactTokensForTokens(
            amountIn, minOut, path, address(this), block.timestamp
        );
        return result[1];
    }

    function _settle(
        address tokenBorrow,
        uint256 amount,
        uint256 premium,
        uint256 received,
        uint256 minProfitBorrow,
        address initiator
    ) internal returns (bool) {
        uint256 owed = amount + premium;
        uint256 floor = owed + (minProfitBorrow > minProfit ? minProfitBorrow : minProfit);
        require(received >= floor, "Profit too low");
        require(IERC20(tokenBorrow).approve(AAVE_POOL, owed), "approve repay");
        uint256 profit = received - owed;
        require(IERC20(tokenBorrow).transfer(owner, profit), "profit xfer");
        emit ArbExecuted(profit, amount, tokenBorrow, initiator);
        return true;
    }

    function setRiskParams(
        uint256 _minProfit,
        uint256 _maxSlippageBps,
        uint256 _maxLoanAmount
    ) external onlyOwner {
        require(_maxSlippageBps <= 500, "slippage");
        minProfit = _minProfit;
        maxSlippageBps = _maxSlippageBps;
        maxLoanAmount = _maxLoanAmount;
        emit RiskParamsUpdated();
    }

    function pause() external onlyOwner { paused = true; }
    function unpause() external onlyOwner { paused = false; }
    function withdrawTokens(address token, uint256 amount) external onlyOwner {
        IERC20(token).transfer(owner, amount);
    }
    receive() external payable {}
}
