There are two types of virtual stock exchanges that are relevant:
- Broker-provided paper trading: You use a simulated brokerage account, but orders are submitted through an actual broker API. This is ideal for testing your Rust application's execution logic.
- Self-hosted virtual exchange: You build a simulated exchange using real or historical market data. This gives you greater control over how orders, fills, slippage, and execution delays behave.
For your POC, I recommend starting with the first option and eventually adding the second.
My recommended options


1. Alpaca Markets — Best starting point for your Rust POC
Recommended
- Free paper-only account available globally.
- REST API and streaming capabilities.
- Simulated orders use real-time quote data.
- You can automate orders directly from Rust.
- No live capital is needed for a paper-only account.
Important: Paper-only accounts have IEX market-data limitations, and simulated fills do not reproduce all real-market slippage or queue effects. 
Alpaca US+1


Create paper trading account https://paper.alpaca.markets/?utm_source=chatgpt.com · Official paper trading documentation https://docs.alpaca.markets/us/docs/paper-trading?utm_source=chatgpt.com


2. Interactive Brokers — Strong alternative
- Paper account supports its Web API and TWS API.
- Extensive order types and markets.
- Useful if your eventual broker will be IBKR.
The important catch is that an IBKR paper account generally requires a funded live account first. 
Interactive Brokers FAQ+1


Interactive Brokers - https://www.interactivebrokers.com/?utm_source=chatgpt.com · Paper API documentation - https://www.interactivebrokers.com/support/faq/content/use-ibkrs-apis-paper-account-629299048?utm_source=chatgpt.com

Your application would behave almost exactly as it would in live trading, but the orders would be simulated.

The POC should capture:
- How many milliseconds the news takes to arrive.
- How long the ticker evaluation takes.
- How long the order request takes.
- Whether the paper order was filled.
- Simulated entry and exit price.
- Profit/loss after estimated trading fees and slippage.
- Whether the position was closed within the five-minute target.
3. One thing I would add to your POC
I would build a small internal virtual exchange simulator as a second testing layer.

This gives you the ability to simulate:
- A stock suddenly rising 5% after breaking news.
- News arriving with a 500 ms or 2-second delay.
- Broker API latency of 100 ms, 500 ms, or 2 seconds.
- Partial fills.
- Slippage.
- Stocks that cannot be sold immediately.
- A stock being halted.
- Multiple tickers arriving simultaneously.
That would let you test the most important question: can your strategy actually make money after execution costs and adverse price movement, rather than merely showing that your Rust application is fast?

My recommendation: start with Alpaca paper trading, then integrate your own simulator for stress testing. The first proves API integration; the second gives you control over testing edge cases. Neither alone proves profitability.