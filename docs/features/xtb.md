# Feature: XTB (PEA and trading accounts)

> Last updated: 2026-12-30

## Context

Imports the member's XTB PEA and trading accounts with their share and ETF positions, read-only. XTB has no
public API any more, see [the decision](../decisions/2026-12-30-xtb-remote-browser-login.md).

**Checked on a real account:** the sign-in, and one PEA in euros with its position, cash and total.
**Not checked:** a trading account that holds shares, an account in another currency, several PEAs.

## How it works

```
XtbPanel → POST /api/xtb/webview/start → xtb-auth /remote/start (Xvnc + Firefox on xstation5.xtb.com)
         ← WebSocket /api/xtb/webview/view/{id} (VNC) → the member signs in
         → GET /api/xtb/webview/status/{id} → DONE: the ticket is encrypted, a sync is queued
sync     → xtb-auth POST /accounts {sessionState} → validation → accounts, holdings, daily snapshot
```

The sidecar reads the `CASTGT` cookie (`CASTGC` in older versions) from the Firefox profile once the member is
signed in, checks it by exchanging it for a service ticket, and closes Firefox. The profile stays on the
`xtb-profiles` volume until the member disconnects.

`POST /accounts` then reads, with that ticket:

| Source | Accounts | What is read |
|---|---|---|
| `wss://api5reala.x-station.eu` | Trading | Open share positions, symbols, balance |
| `https://ipax.xtb.com` (gRPC-Web) | PEA | List of the PEAs, balance, positions |

Demo and archived accounts are left out.

### What is imported

- **Account types**: a PEA becomes `PEA`, a trading account `COMPTE_TITRES`. XTB opens a trading account with
  every PEA: it is only created in Picsou once it holds something, and then followed even at zero.
- **Amounts**: everything is stored in euros. An account in another currency uses the day's rate, and the import
  stops when there is none. A line's cost is its value times the ratio of XTB's two prices, both in the
  instrument's currency, so it needs no rate.
- **Tickers**: XTB gives no ISIN. The country suffix becomes the exchange suffix the price sources use
  (`ABC.FR` → `ABC.PA`). An unknown suffix is kept, and the line keeps XTB's value.
- **CFDs** are not listed as holdings. Their profit or loss is in the cash of the account.

XTB is provider-valued (`PROVIDER_VALUED`): a market quote that contradicts XTB's own value of a line is dropped.

### Key files

- `services/xtb-auth/`: `remote.py` (sign-in), `session.py` (ticket), `protocol.py` and `portfolio.py` (trading),
  `ipax.py` and `pea.py` (PEA)
- `backend-rs/src/connectors/xtb/`: routes, sign-in attempts, validation, write
- `frontend/src/components/sync/XtbPanel.tsx`

## Technical choices

| Choice | Why | Rejected alternative |
|--------|-----|----------------------|
| Refuse the whole answer when one account cannot be read | A missing PEA would look like a closed one | Import what was read |
| A small protobuf decoder in `ipax.py` | Four messages, a dozen fields | A protobuf dependency and generated code |
| Compare the positions with XTB's market value (2 %, at least 5) | Prices move between the two reads | An exact match, which fails while markets are open |

## Gotchas / Pitfalls

- **The ticket can also trade.** Never add an order message to the sidecar. `ipax.METHODS` is the list of calls it
  may make, and a test fails when it changes.
- **The session is short** (a few hours). The nightly sync reports it as expired and does not retry until the
  member signs in again.
- **Firefox shows its terms of use first** on a new profile: the member clicks "Continue".
- **The PEA list needs the token of the trading account that owns it.** The token of the person is refused.
- **Other tax wrappers** (IKE, IKZE, ISA) are skipped and logged by type: nobody has checked them.
- **Picsou Desktop** lists XTB as unavailable: it ships neither Firefox nor Xvnc.
- Past operations and dividends are not imported.

## Tests

- `services/xtb-auth/test_*.py`: sign-in, both protocols, partial answers, sidecar key, Firefox policy
- `backend-rs/tests/integration/connectors/xtb.rs`
- `frontend/src/components/sync/XtbPanel.test.tsx`

Every fixture is synthetic.
