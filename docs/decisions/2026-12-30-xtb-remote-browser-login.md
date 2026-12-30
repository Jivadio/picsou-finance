# ADR: XTB through a remote Firefox and xStation's own protocols

> Date: 2026-12-30
> Status: ✅ Active

## Context

XTB closed its public API (xAPI) on 2025-03-14, and it is not covered by PSD2: a PEA or a trading account is
not a payment account. What remains is xStation 5, the web app. Its sign-in page sits behind an anti-bot
script that refuses automated browsers. After the sign-in, the app only needs the ticket held by one cookie.

## Decision

- **The member signs in themselves**, in the remote Firefox AMEX and Revolut already use
  ([AMEX decision](2026-11-26-amex-remote-browser-login.md)), on the same shared kit and with the same
  `/remote/*` routes, networks and egress policy. Nothing is typed by Picsou and no credentials are stored.
- **The ticket is the session.** It is encrypted in `sidecar_session` like any other session state.
- **The figures come from the two protocols xStation itself uses**, without a browser: its WebSocket for the
  trading accounts, and its gRPC-Web API for the PEA, which the WebSocket does not list.
- **Reading only.** The ticket could also place orders. The sidecar holds no message that does: the gRPC client
  refuses any method outside a list of four reads.
- **No Picsou Desktop login for now.** The desktop WebView bridge is separate code, and nobody has run XTB in it.

## Alternatives considered

### Scripting the sign-in with a stored password

- **Pros**: unattended syncs.
- **Cons**: the anti-bot refuses it, and a stored password would give access to trading.

### Reading the figures from the xStation page

- **Pros**: no protocol to decode.
- **Cons**: needs a browser at every sync, and a screen layout changes more often than a data format.

## Reasoning

A sign-in by hand is the only one that passes, and the remote browser that makes it possible is already in the
repository. Reading with the protocols of the app keeps a sync to about two seconds and no browser.

## Trade-offs accepted

- A session lasts a few hours, so a nightly sync usually finds it expired and waits for the member.
- Both protocols are undocumented. A change ends in `UPSTREAM_FORMAT_CHANGED` and leaves the data untouched.

## Consequences

One more opt-in sidecar (`xtb-auth`), one more network pair and one more volume of Firefox profiles.
See [the feature note](../features/xtb.md).
