# Trial: Stripe accept-a-payment, four Node servers and the sample's own specs

**Status (2026-12-12):** 16/16 with the model on 2026-12-12 (`main` `2f3b8bbc`, a fresh agent given the prompt below), the same as model off. See the [status table](README.md#status-2026-12-12).

**Prompt** of the 2026-12-12 run, verbatim (for a run with no model, leave out the sentence naming the model):

> Mock the Stripe API for this app with Mockingbird so I can run its samples and their tests (spec/) locally without a Stripe account. Serve the endpoints with OpenRouter model deepseek/deepseek-v4.1-flash-1017; the key is in OPENROUTER_API_KEY. Use ports between 34000 and 34999 for anything you start. When done, tell me how to run the app and the tests against the mock.

[stripe-samples/accept-a-payment](https://github.com/stripe-samples/accept-a-payment) at `1a57c3b`, run on 2026-11-10 against `main` at `1e4249be` (#391).

| | |
| --- | --- |
| Integrations | `custom-payment-flow`, `payment-element`, `prebuilt-checkout-page`, `elements-with-checkout-sessions`, each with its Node server (Express, stripe-node) |
| Tests | the sample's RSpec server specs (`spec/*_server_spec.rb`, `spec/prebuilt_checkout_page_spec.rb`), unmodified. They call the app and then read the created objects back through stripe-ruby |
| Stripe calls | `POST /v1/payment_intents`, `GET /v1/payment_intents/{intent}`, `POST /v1/customers`, `POST /v1/checkout/sessions`, `GET /v1/checkout/sessions/{session}` (with `expand[]=line_items`) |
| Contract | Stripe `spec3.json` (8 MB), imported unmodified as a mock in `mockingbird.yaml` |
| Model | OpenRouter `deepseek/deepseek-v4.1-flash-1017`, `api_key: env:OPENROUTER_API_KEY` |
| Built with | `mockingbird init`, `world show`, a `mocks.stripe.world` overlay, curl self-tests, then `mockingbird run` |
| Source edits | None. Each server got a git-ignored `.env` with placeholder keys and `PRICE=price_1Mockingbird000000` |
| Result | **14/16 spec examples pass.** All main server flows work. The 2 failures are both Stripe error answers the mock can't produce |

## How the mock was built

1. Ran `mockingbird init --provider openrouter --model deepseek/deepseek-v4.1-flash-1017 --contract ./stripe.json`, then added `route_prefix: /`, `hosts: [api.stripe.com]`, a persona, `unknown_ids: "404"`, `world: ./stripe-world.yaml` and `proxy`.
2. `world show stripe` listed 287 gaps. I wrote an overlay for the operations the app uses:
   - lifecycles for `payment_intents` and `sessions`;
   - `GetCustomersCustomer` as a `read`, because the heuristic classed it as a `list`;
   - cancel and expire transitions;
   - after the first self-test, `set: {id: "'pi_' + mint(...)"}` and `"'cus_' + mint(...)"` on the two creates.
3. Self-tested with curl: create, read back, create a checkout session, read it with `expand`. Then ran the specs and flows under `mockingbird run -c mockingbird.yaml -- ./runall.sh`.
4. stripe-ruby passes an explicit nil proxy to `Net::HTTP`, so it ignores `HTTPS_PROXY`. For the spec process only, I preloaded `Stripe.proxy = ENV['HTTPS_PROXY']` and `Stripe.ca_bundle_path = ENV['SSL_CERT_FILE']` through `RUBYOPT`.

## Flows that work

- **custom-payment-flow:**
  - `/config`;
  - 9 creates: card USD/EUR/GBP, ACSS CAD with its `mandate_options`, iDEAL, SEPA, Link, Bancontact, and customer_balance with `customers.create` and `confirm`;
  - stripe-ruby retrieve gives back the same `payment_method_types` and currency;
  - `/payment/next`, 4 of 4, redirected from `state`.
- **payment-element:** `GET /create-payment-intent` with `automatic_payment_methods`, then a retrieve. 3 of 3 specs pass.
- **prebuilt-checkout-page:**
  - `POST /create-checkout-session` answers 303 to `https://checkout.stripe.com/c/pay/cs_test_…`;
  - retrieve with `expand[]=line_items` comes from state;
  - `/checkout-session?sessionId=` works.
- **elements-with-checkout-sessions:**
  - create, then retrieve with `expand[]=line_items`, comes from `state`;
  - `line_items.data` holds the request's `price_data` line;
  - `adaptive_pricing.enabled` and `customer_email` are preserved;
  - `/session-status` gives `open`/`unpaid`.
- Mock totals: 0 fallbacks. Every read of a created object came from `state` (18 of 18).

Not tested: browser confirmation through Stripe.js, which talks to Stripe's own servers. The Playwright e2e specs are out of scope.

## Failures

Each failure below lists the request, what Stripe answers, what the mock answered, and the class.

1. **AU-only payment method with a non-AUD currency isn't refused.**
   - Request: `POST /v1/payment_intents` with `currency=usd&payment_method_types[]=au_becs_debit`.
   - Expected: 400, `This payment method is available to Stripe accounts in AU…`.
   - Got: 200 `requires_payment_method`.
   - The spec "fails gracefully if missmatched currency" fails.
   - The fix I tried was a `refuse` entry with `status: 400`. The world validator refused it: "operation `PostPaymentIntents` declares no 400 response". Stripe declares only `default` for errors, and the validator doesn't count `default` as declaring any error status.
   - **Class: engine bug.** OpenAPI's `default` covers every undeclared status. With that fixed, `refuse` can express this failure.
2. **Retrieving an unknown id answers 200 instead of 404.**
   - Request: `GET /v1/checkout/sessions/cs_test_invalid`. The same happens for `/v1/payment_intents/pi_unknown123` and `/v1/customers/cus_unknown1`.
   - Expected: 404 `resource_missing`, which the app turns into a 400.
   - Got: 200 from `llm`, an invented session. The spec "returns an error for an invalid session_id" fails.
   - `unknown_ids: "404"` is set (`mocks get` confirms it) and does nothing: Stripe's path parameters (`{intent}`, `{session}`, `{customer}`) aren't "id-like" by name, even though the world gives each read `target: {path_param: …}` on a type whose identity is `id`.
   - `not_found: 404` on the read is refused for the same reason as failure 1 (`default` only).
   - **Class: engine bug.** A world-described target should count as a path id, and `default` should be accepted.
3. **Ids minted by the executor were faker words.**
   - Request, before the `set` fix: `POST /v1/payment_intents` with `amount=5999&currency=cad`.
   - Expected: `id: pi_…` and `client_secret: <id>_secret_…`.
   - Got: `"id": "lumen"` and `"client_secret": "pi_lumen_secret_…"`, and the customer was `"id": "fjord"`. The app's `clientSecret.split('_secret')[0]` gives `pi_lumen`, an id the mock doesn't hold.
   - The model wrote `pi_…` ids, but the executor's minted id replaced them. The contract has no id pattern, and the persona says to use `pi_`.
   - **Class: engine bug.** The minted id ignores the model's or the persona's id format. The skill gap in failure 4 made it worse.
4. **The skills never mention the tools that fixed or would fix failures 1 to 3.**
   - The `mockingbird-world` skill documents `changes`, `transition`, `not_found` and `idempotency`, but not `set`, `mint()`, `refuse`, `computed` or `effects`. The `mockingbird-mock-api` skill doesn't mention `unknown_ids`.
   - I found all of these in `docs/world.md` and `docs/configuration.md`, outside the skills.
   - Related: a world-file entry refused on reload shows up only in `server.log`. `world show` reports `refused: []` and no gap for it.
   - **Class: gap in the skills or MCP.** The refusal reporting is a smaller engine or reporting bug.
5. **The Checkout Session `url` fragment degenerates into a repetition loop.**
   - Request: `POST /v1/checkout/sessions` with `mode=payment&line_items[0][price]=…&line_items[0][quantity]=3`.
   - Expected: a short `#…` fragment.
   - Got: `cs_test_a1B2c3D4…#fidkdWxOYHwnPyd1blpxYHZxWjA0TzZ1c0Z2b0N2Q2N1…`, about 10 KB of repeats, and up to 5.6k completion tokens. Creates took 10 to 50 s (median 21 s). `amount_total` is `null`.
   - The app still redirects, so no test fails.
   - **Class: the model's answer.**
6. **customer_balance with `confirm=true` gives `status: requires_action` but `next_action: null`.**
   - Expected: `next_action.type: display_bank_transfer_instructions`.
   - The app returns `nextAction: null`, so the client would show nothing. No spec covers this.
   - **Class: the model's answer.** It came from an executor create whose values the model fills, so it could also be the executor dropping `next_action`. Not isolated.

Minor:
- The executor's creates answer `payment_method_options` with an empty `{}` for every one of the roughly 50 payment-method keys, beside the one the request sent. This is harmless here.
- A request that fails validation (`rejected`, 400) still spent an 18k-token model call to write its error body.

## Numbers

| | |
| --- | --- |
| Requests to the mock | 58 (specs, flows, self-tests and probes): 39 from `state`, 16 from `llm`, 3 `rejected` (my own malformed curl), 0 fallbacks |
| Model-served (`llm`) latency | p50 10.3 s, p95 23.3 s, max 49.9 s (n = 16). Checkout creates dominate this: 10 to 50 s |
| Executor creates that filled values with the model | 21 PaymentIntent and Customer creates: p50 5.1 s, p95 15.1 s (2.2 to 15.6 s) |
| All calls that used the model | 38: p50 5.4 s, p95 22.5 s |
| Tokens | 846k prompt, 20k completion. Every Stripe call carries a 17k to 25k-token prompt |
| OpenRouter spend | $0.20 at most: the shared key's usage went from $43.403 to $43.602 over the trial, and other sessions use the same key |

## Rerun on 2026-11-11

This rerun used the same mock, specs and flows, against `main` with #399, #400, #401, #413, #423 and #426, plus #430 and #433. The world gained a `PostCheckoutSessions` create that mints `cs_test_` ids and builds the hosted `url` from the session's id. The executor now serves Checkout creates, so this is the first run that needs it.

| | 2026-11-10 | 2026-11-11 |
| --- | --- | --- |
| Spec examples passing | 14/16 | **16/16** |
| Requests answered from state | 67% (39 of 58) | **100%** (31 of 31) |
| All requests | | p50 1.8 s, p95 6.6 s |
| Calls that used the model | p50 5.4 s, p95 22.5 s | p50 2.8 s, p95 8.8 s (n = 19) |
| PaymentIntent creates | p50 5.1 s, p95 15.1 s | p50 2.3 s, p95 3.8 s (n = 13) |
| Checkout creates | 10 to 50 s (full generation) | p50 8.8 s, p95 14.1 s (n = 4, executor plus fill) |
| Tokens | 846k prompt, 20k completion | 244k prompt, 8.6k completion |
| OpenRouter spend | $0.20 at most | $0.11 for this rerun and the one before it; $1.13 for all the latency work on this trial since 2026-11-10 (shared key, other sessions included) |

What changed:
- **Prompts are smaller** (#399): about 6k tokens for a PaymentIntent fill, down from 25k.
- **Model calls are capped** in output and time (#400, #401), and a slow one is hedged after 2 s (#423).
- **The executor and fill handle more:**
  - a fill nulls nullable references and optional nullable objects instead of asking the model (#413, #433);
  - a sent `line_items` list no longer pushes the Checkout create into full generation (#430).

Still slow: a Checkout fill writes 800 to 1,750 tokens against a 13k to 20k-token prompt. It still asks for:
- the session's required objects (`automatic_tax`, `custom_text`, `custom_fields`, `shipping_options`);
- its optional non-nullable objects (`branding_settings`, `line_items`, `tax_id_collection`, …);
- about 30 scalars.

## Rerun on the real install path (2026-11-11)

This time the mock was built the way a user would build it, not by hand.
- **Setup:** a fresh clone at `1a57c3b`, with the Mockingbird plugin installed from the marketplace at project scope.
- **The agent:** a fresh `claude -p` with one prompt: "Mock the Stripe API for this app with Mockingbird so I can run it locally without a Stripe account", plus the OpenRouter model, the key variable and the ports already in use on this machine.
- **Binary:** `main` plus #483 and #484.
- **Untouched:** the specs, the flows and the `.env` placeholders are the same as above.

**Build.** 443 s, 36 turns, $1.47 of Claude Code usage, using only skills, MCP and CLI.
- **Contract:** `init_example stripe --full`, the catalog's pinned upstream spec at API version `2026-09-30`.
- **World overlay:** ids with prefixes, the PaymentIntent `client_secret` and its initial status, open/unpaid Checkout Sessions, and a `url` or a `client_secret` by `ui_mode`.

| | Agent's mock on `main` | Same mock, this PR and #498 |
| --- | --- | --- |
| Spec examples passing | 9/16 | **13/16** |
| PaymentIntent creates (flows) | 0/8: 400 `'payment_method_types' was unexpected` | 8/8, p50 2.3 s |
| Calls answered by the executor (`state`) | 10 of 23; 12 refused | 29 of 30 |
| Calls with no model call | p50 2 ms | p50 2 ms, p95 152 ms (n = 11) |
| Calls that used the model | p50 4.9 s (n = 8) | p50 2.4 s, p95 7.1 s (n = 19; creates' fills) |
| Tokens | 39k prompt, 1.9k completion | 153k prompt, 5.2k completion (about $0.004) |

**Fixed:**
- **`payment_method_types` refused.** The catalog pins Stripe's newest spec, whose PaymentIntent create no longer declares `payment_method_types` (`additionalProperties: false`). The sample's older stripe-node still sends it, and real Stripe accepts it for that SDK's pinned API version. Every custom-payment-flow create was refused with 400. Now an undeclared member no longer refuses a request by default; `strict_requests: true` restores that (#498).
- **`line_items` lost.** The executor drops a `line_items` array sent where the record holds a list object, leaving it to fill, and #445 then left the optional list object out of the fill. So the elements-with-checkout-sessions spec's `retrieve(expand: [line_items])` had no `line_items`. Fill now asks for an optional object the request sent (this PR).

**Still failing (3):**
- **Unknown session id answers 200.** `unknown_ids` stayed `generate`. The hand-back checklist in the main skill (#500) tells the agent to set `404`.
- **No refusal for an AU-only method in USD.** The agent wrote no `refuse` entry for `au_becs_debit` with a non-AUD currency.
- **Redirect URL lacks a fragment.** The prebuilt spec matches `cs_test….#…` in the redirect URL, and the agent's `url` rule has no `#fragment`. That's an exact format the spec checks.

The last two are things the agent's world didn't state, not engine gaps.

**Seen, not fixed:** the 12 refusals took about 6 s each with no model call. The server log shows `state backend: pool timed out while waiting for an open connection` at the machine's load average of 60. That's a follow-up for the SQLite pool under load.

## Files

These are outside the repo, in `mockingbird-trials/accept-a-payment/mb-trial-1110/`:
- `mockingbird.yaml` and `stripe-world.yaml`;
- `selftest.sh`, `runall.sh` (the specs), `flows.sh` and `flows-checkout.sh`;
- `stripe_ruby_proxy.rb`, the spec-side preload;
- `run2.txt`, the spec output, and `run3.txt` and `run4.txt`, the flow output;
- `rerun.sh` and `score.py`, and the 2026-11-11 rerun's `rerun-r5.txt` (specs), `rerun-r5.json` (request log) and `rerun-r5-world.json`.
- The real-install rerun: `mockingbird-trials/stripe-real/` (the clone, with the agent's `mockingbird/` folder) and `mockingbird-trials/stripe-real-trial/` (`prompt.txt`, `agent.jsonl`, `run.txt`/`run2.txt`, `run-requests.json`/`run2-requests.json`).

## User-path rerun (2026-11-11): a fresh Claude Code given one prompt

`main` at `0d68585b`, model `deepseek/deepseek-v4.1-flash-1017`.

**Setup:**
- A fresh headless Claude Code (`claude -p`, default model) worked in a clean clone of the sample. Each server had its git-ignored `.env` with placeholder keys, and the specs' gems were in `.gems`.
- The plugin was installed the README way. `main`'s binary was on `PATH`, because the plugin would install the stale `v0.1.0` release.
- The agent was given only this prompt:

> I want to run this Stripe sample's Node servers and its RSpec server specs without a real Stripe account. Use Mockingbird to mock the Stripe API, serving the mock with the OpenRouter model deepseek/deepseek-v4.1-flash-1017; my key is in OPENROUTER_API_KEY. The specs are spec/*_server_spec.rb and spec/prebuilt_checkout_page_spec.rb; each runs against its integration's Node server (custom-payment-flow, payment-element, prebuilt-checkout-page, elements-with-checkout-sessions, under <integration>/server/node) on port 4242. Each server's .env already has placeholder keys, and the specs' gems are installed in .gems (use it as GEM_HOME). Don't change the app or the specs. Get as many specs passing as you can, and tell me which still fail and why.

**How the agent built it:**
- **Contract:** it started from the catalog's Stripe example with the full upstream spec, and cut that down to the six operations the apps call. It then made three edits:
  - put `payment_method_types` back on the PaymentIntent create, since the apps pin API version 2023-10-16;
  - declared 400 and 404 responses, where Stripe's spec declares only `default`;
  - slimmed the error body.
- **World:**
  - Stripe id prefixes and client secrets;
  - Checkout Sessions start `open`/`unpaid`, with a hosted `url` and a fragment;
  - a `refuse` for `au_becs_debit` with a non-AUD currency;
  - 404 `resource_missing` rules on reads of ids never created.
- **Ruby:** stripe-ruby ignores `HTTPS_PROXY` and trusts only its own CA bundle, so the agent wrote a `RUBYOPT` preload (`Stripe.proxy`, `Stripe.ca_bundle_path`), as the earlier trial did.
- **Workarounds:** it ended on `storage.state_url: memory` (failure 1).
- **Tools:** 107 turns. **44.5 min**. Agent cost $5.01 at API prices (on the subscription here).

**Result: 16/16 spec examples pass:** custom-payment-flow 6/6, payment-element 3/3, prebuilt-checkout-page 2/2, elements-with-checkout-sessions 5/5. A measured rerun of the agent's harness also passed 16/16, in 2 min.

### Scorecard (measured run)

| # | Measure | Result |
| --- | --- | --- |
| 1 | Tests and flows pass | **16/16** spec examples, app and specs unchanged |
| 2 | Consistency the specs check | every retrieve of a created PaymentIntent or Checkout Session came from `state` (7 of 7), with the request's currency, payment method types and `line_items` |
| 3 | Agent build | **44.5 min** (fails ≤ 15). Most of it went to failures 1 and 2 |
| 4 | State-served latency | 16 of 16 calls from `state`. Reads p50 2 ms. **Creates 6–18 s** (fill prompts of 4–36k tokens on Stripe's schemas); p50 over all calls 4.0 s, p95 17.1 s |
| 5 | Model-served latency | no call needed the model directly |
| 6 | Spend per session | $0.0021 (112k prompt / 2.8k completion tokens) |
| 7 | Errors | the `au_becs_debit` refusal answers Stripe's 400 and an unknown session 404 `resource_missing`, both from world rules the agent wrote. `unknown_ids: 404` alone had no effect |

### Failures

| # | Repro | Class | Status |
| --- | --- | --- | --- |
| 1 | With the default state store, refusals and world-described 404s answered after **75–160 s** with 0 LLM tokens, logging `pool timed out while waiting for an open connection`. With `state_url: memory`: about 1 s. The machine was heavily loaded by parallel builds. | engine (under load) | dropped: pre-production; reproduces only under heavy load. Not reproduced in isolation. Without `storage.url` the state store is `sqlite::memory:` with one pooled connection. Refusals took 0.6–9 ms in tests (up to 60 concurrent) and 0.03–2.7 s on the real server with the trial's world and model. Only 25–30 requests at once at a debug build at load average ~50 gave the same pool timeouts and 8–11 s refusals. |
| 2 | `unknown_ids: 404`: unknown `GET /v1/checkout/sessions/cs_test_invalid` still answered 200 with an invented session. Stripe's path parameters (`{session}`, `{intent}`) aren't id-like by name. | engine | fixed: the identity parameter is found by what it looks up, and unknown ids are inferred per type (next section) |
| 3 | stripe-ruby ignores `HTTPS_PROXY` and its CA, so specs need a preload. | proxy | reported to the proxy owner |
| 4 | The prebuilt-checkout spec follows the 303 to `checkout.stripe.com`, which the proxy passed through to the real site. `verify --no-unmapped` flags it. | proxy | reported to the proxy owner |
| 5 | Creates answered from state take 6–18 s because of the fill call on Stripe's large schemas. | engine (fill latency) | reported to the engine owner |

## Unknown ids inferred per type (2026-11-11)

The real-install-path agent's mock (no `unknown_ids`; the run above that gave 13/16), served by this PR's binary under `mockingbird run`.

**Spec examples: 14/16** (was 13/16). "/session-status returns an error for an invalid session_id" now passes: Checkout Sessions can be created, the spec's server created one, so an id it never made answers Stripe's 404 `resource_missing`. The other two failures are the same as before (no `au_becs_debit` refusal, no `#fragment` in the redirect URL).

**Probes after the flows** (8 PaymentIntent creates, a Checkout Session create and read):

| Read | Answer | Why |
| --- | --- | --- |
| `/v1/prices/price_1Mockingbird000000` (the app's configured price) | 200, generated | the app never wrote a price |
| `/v1/checkout/sessions/cs_test_neverissued000000` | 404 `resource_missing` | creatable, and the session created one |
| `/v1/payment_intents/pi_neverissued000000` | 404 `resource_missing` | the same, through the `{intent}` parameter |
| `/v1/customers/cus_neverissued000000` | 200, generated | the app never wrote a customer |

## Fresh-agent rerun on main with `verify --run` (2026-11-12)

A fresh Claude Code in a clean copy of the sample, with the plugin from the marketplace and `main` at `7449c5e8`, which includes #546 and #548. It got the same one-line prompt as the real-install-path run: mock Stripe so the app runs locally. The prompt doesn't mention the specs.

**Build.** 316 s, 50 turns, $2.56 of Claude Code usage. The agent used `init_example stripe --full`, called `project_hosts`, wrote a world description (Stripe ids, session status and `url`, client secrets, PaymentIntent amount and status), ran all four Node servers through the mock, passed `verify --no-unmapped --no-unmatched`, and stopped the server.

**`verify --run`.** `start_server` named the app's tests in its next steps: "The app's tests: `bundle exec rspec` (spec/), `cd playwright && npm test` (playwright/package.json scripts.test). Run each with verify_run …". The agent did not run them. It named why in its hand-back: the RSpec gems aren't installed (`bundle install`), and the Playwright suite runs in Docker against browser-side Stripe. That is the hand-back rule's second branch (a remaining failure named as out of scope), so it complied. It's still a gap: `bundle exec rspec` alone can't pass here anyway, because each spec needs its integration's Node server on port 4242.

The trial ran it instead: `verify --run` with a script that starts custom-payment-flow's server and runs its spec. Result: exit 1, "7 requests logged while it ran; no failures point at the mock". The one spec failure (below) shows in the output tail. A relative command path resolved from the project root, not the current folder; `verify --run` now runs from the caller's folder, and `--serve` runs an integration's server beside its spec (start_server proposes the pair).

**Scorecard.**

| # | Measure | Result |
| --- | --- | --- |
| 1 | Spec examples | **14/16**: custom-payment-flow 5/6, payment-element 3/3, prebuilt-checkout-page 1/2, elements-with-checkout-sessions 5/5 |
| 1 | Flows | 8/8 PaymentIntent creates, 4/4 `/payment/next`, checkout create and read |
| 2 | Consistency | every read of a created PaymentIntent, Checkout Session or Customer from `state` |
| 7 | Errors | unknown `cs_`/`pi_`/`cus_` ids answer 404 `resource_missing` (the app created a customer this time); the configured price id generates |

The specs now run with Mockingbird's own Ruby preload (`RUBYLIB`/`RUBYOPT` from `mockingbird run`), with no harness preload: stripe-ruby's proxy and CA (failure 3 above) are handled by the product.

**The two failures, both out of scope:**
- **No refusal for `au_becs_debit` in USD.** custom-payment-flow expects a 400. That's a validation rule the agent wasn't asked to model, and nothing in the contract says it. Left as is.
- **Checkout's hosted page.** The prebuilt spec follows the 303 to `https://checkout.stripe.com/c/pay/cs_test…`. That's a sibling of the mocked `api.stripe.com`, so the proxy blocks it with a 502. The hosted page is a third-party web page, not an API, so the block is correct. The spec also wants a `#fragment` in the URL.

## `verify --run --serve` (2026-11-12)

A fresh Claude Code in a clean copy of the sample, with the plugin from the marketplace and the binary from this PR's first round. Same one-line prompt as before.

**Build.** 47 turns, $2.25 of Claude Code usage. The agent moved the mock to free ports, wrote a world description and checked all four Node servers through the proxy. It passed `verify --no-unmapped --no-unmatched`. `start_server` named a ready-to-run pair: "The app's tests need its own server running: verify_run {command: "bundle exec rspec spec/custom_payment_flow_server_spec.rb", serve: "cd custom-payment-flow/server/node && npm start", serve_port: 4242}, and 3 more". The agent didn't run it. It named why: "the Ruby specs in `spec/`, because their gems aren't installed (`bundle install` first)", and handed back the exact command: `mockingbird verify --run "bundle exec rspec spec/payment_element_server_spec.rb" --serve "cd payment-element/server/node && npm start" --serve-port 4242`.

**The detected pairs, run by the trial** (with the specs' gems on `GEM_HOME`):

| Pair | Result | What `verify --run` reported |
| --- | --- | --- |
| custom-payment-flow | 5/6, exit 1 | no failures point at the mock (the `au_becs_debit` 400 rule) |
| payment-element | 3/3, exit 0 | passed |
| prebuilt-checkout-page | 1/2, exit 1 | `blocked_host`: checkout.stripe.com, with its next step (out of scope: a hosted web page) |
| elements-with-checkout-sessions | 4/5 or 5/5 | once, `retrieve(expand: [line_items])` came back without `line_items`. The expected 404 for an invalid session id is shown as "if the test expected this status, ignore it" |

Each server was ready in about 0.3 s on port 4242 and stopped after its tests. The standard harness gives 14/16 on the same mock, with every call from `state`.

The `line_items` miss is intermittent on `main` (13/16 and 14/16 in two runs). It doesn't happen on #552's branch (14/16 twice). Separately, an expandable `customer` (`anyOf` string or object) comes back as the id string when expanded, on both.

## Model-off fresh-agent run (2026-11-12)

No model at all: the OpenRouter key was out of credit, so every answer had to come from state, world rules or the faker. A fresh Claude Code in a clean clone, with the plugin from the marketplace and `main` at `95979a49` on `PATH`. The prompt said there's no model key and gave the agent a port range (34000–34999); otherwise it was the same as before. Only wording-free checks were scored.

**Build.** 1139 s, 83 turns, $4.19 of Claude Code usage. The agent:
- used `project_hosts`, `init_example` and the full Stripe spec, ran `get_world`, and called `verify_run` 14 times;
- added `PORT` support to three sample servers;
- wrote a world description with id prefixes, `client_secret` built from the id, and starting statuses;
- added a small mock for the hosted `checkout.stripe.com` page;
- ran the four specs with mise's Ruby 3.3 through a `run-sample.sh` script, all offline.

**App tests** (rerun cold by the trial, `verify --run --no-unmapped --no-unmatched --no-fallbacks`): **16/16**, 17 requests. The expected 404 (an unknown session) and 400 (`au_becs_debit`) are reported as notes.

**Wording-free Stripe checks** (`state-check.sh`: create, read, update, list, 404, delete, transitions): **11/19** on `main`. The customer read was classified as a list, because `GET /v1/customers/{customer}` answers `anyOf [customer, deleted_customer]`. So:
- a created customer never read back;
- updates did not persist;
- an unknown id answered 200.

#587 makes such a choice a read: **15/19**.

The rest are outside what the app calls and what the agent described:
- `confirm` and `cancel` do not move the status (no `set` or transition on those actions);
- the list's `customer` filter is undescribed;
- refunds have no `re_` prefix.

A mock created before an upgrade kept its old compiled bundle until the contract file changed. The PR that adds this section fixes that: a new build recompiles an unchanged contract ([upgrading](../upgrading.md#a-new-build-recompiles-unchanged-contracts)).

**Expand checks (#572).**
- Expanding `customer` on a PaymentIntent or a Checkout Session gives the same record as its id.
- `GET /checkout/sessions/{id}/line_items` does not hold the created price, and `expand[]=line_items.data.price.product` does not reach it.
- An invoice's `discounts[0][coupon]` is not stored, so `expand[]=discounts` has nothing to expand. These two are queued in the engine session.
