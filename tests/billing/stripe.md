# Private billing rehearsal

This is a fictional processor, a real Rust Worker using disposable SQLite and the Web billing client. The private Web checkout can run its actual page action and loader against the same Worker. The harness has no processor client, write API, public listener or network fallback. The receiver has no route in the deployment configuration. These checks cannot establish remote delivery.

## Run on a permitted isolated hosted runner

Start with reviewed private Core and Web checkouts from the paired M7 PRs. Use Node 24.22.3, the repository Rust toolchain, the wasm32-unknown-unknown target and worker-build 0.8.7. Supply absolute checkout directories in CORE and WEB. Use the runner's locked dependency setup. Supply no processor or production bindings.

```sh
set -eu
test -n "$CORE" && test -n "$WEB"
test "$(git -C "$CORE" branch --show-current)" = gn02-m7
test "$(git -C "$WEB" branch --show-current)" = gn02-m7
git -C "$CORE" rev-parse HEAD
git -C "$WEB" rev-parse HEAD
cmp "$CORE/crates/gateway/test/web/billing-wire.ts" "$WEB/src/lib/server/billing-wire.ts"
(cd "$CORE/crates/gateway" && npm ci && worker-build --release)
(cd "$WEB" && npm ci && GANNET_CORE="$CORE" node scripts/billing-pair.mjs)
```

The regular Core gateway job runs `node test/stripe.mjs` after building the exact Worker. That command imports a pinned copy of the Web module so neither CI job needs cross-repository access. Type imports are erased by Node. The paired command verifies identity of those bytes and uses the full Web form and loader instead. Use the existing Boat job for browser checks. The synthetic browser examples and Node page integration are separate evidence.

## What to verify

1. The owner action asks Rust for a quote and confirms it at the returned revision. The system registers the resulting purchase once through `POST /system/billing/stripe-link`. Rebinding any object, invoicing the wrong customer or paying a linked invoice via the old normalized event path must fail.
2. Only `POST /webhooks/stripe/test/v1` accepts the raw snapshot. HMAC-SHA256 covers the exact timestamp, a dot and the unchanged UTF-8 bytes. The timestamp must be unique and within 300 seconds. A current or rotating previous key may match any v1 signature. The size limit is 262144 bytes. Expect 401 on a changed byte, duplicate timestamp or stale signature, 400 on duplicate JSON members, 409 on an incomplete or contradictory purchase and 503 on a failed API read. No failure may grant credit.
3. Session and subscription notices leave credit at zero. Race an invoice and intent, drop an acknowledgement and verify one posting. The API fee and net must balance exactly. The pending amount clears when the charge balance transaction becomes available. Restart storage, repeat the event and send a different delivery for the same purchase. Expect exactly one paid invoice, one posting and one seat per plan. For an additional seat, the line quantity is one and the subscription total must be two. The wrong total must yield 409. Replaying the original paid invoice after the addition must preserve two seats and two postings.
4. The owner page and internal cash report compare exact strings. A $200 top-up adds $204, a $10,000 top-up adds $12,500. Returning the unused $200 removes $204 and leaves negative $6.10 net. A return arriving first prevents any grant. Across plans, three distinct failures disable reload. Re-enabling and paying one $200 reload uses the $200 cap. Replaying a cancellation boundary leaves $0 monthly and $204 wallet, with no active seats. The signed system scheduler alone advances the simulated boundary.
5. An expired session does not end a purchase by itself. The order keeps its seat and plan lock until the session is expired or complete and unpaid, the invoice is void, the intent is canceled with nothing received, no charge succeeded and the subscription no longer bills the purchase. A new plan's subscription must be canceled or incomplete_expired. An unpaid addition or upgrade must still bill the plan the account already has. An unpaid renewal needs its subscription to be canceled, and then ends the plan and returns its seats. Until then expect HTTP 409 on `checkout.session.expired`, so the processor repeats it, or 503 on a failed read. A declined card returns 200 and leaves a plan order pending. After the records agree, lose the reply, restart, repeat the event and send the void, cancellation and deletion notices. Expect one release and one seat for another account. A later payment adds no credit and no seat and puts the account under review.
6. The charge shows the total that the processor returned. Every verified read of it counts, even when the event that led to the read is refused or cannot be read in full. Show $50 of a $200 top-up as returned and repeat the payment notice. Expect 409 on the notice, a suspense of negative $50 and 409 on every new hold, model call, computer, purchase, reload and renewal. Work that is already held still settles once. Other accounts keep spending. A forged, mismatched or failed read changes nothing, and a lower total never restores spending. Raise the total to $200 and restart. Send the two refunds in either order, more than once and with a lost reply. Expect spending to stay paused until both are recorded, then one removal of $204 and zero suspense. If earlier work spent that credit, the order stays under review.
7. The first registration moves an unlinked `2+billing-v1` account to `2+billing-v2`. Account and capacity writers must stop together before restore. The drill saves both at the pending checkout, pays, requires HTTP 409 on downgrade, removes the link-count marker in scratch storage only and requires 503 after reopen. It restores the paired checkpoint, refuses an unregistered replay, registers again and expects one posting. Never remove a version guard to permit a downgrade. Never restore one writer in isolation.

## Bindings and cleanup

The harness creates separate in-memory owner, system, current and previous signing keys. It supplies synthetic mode, a controlled scheduler clock and an expiring fictional M6 account ticket. STRIPE_TEST_CONFIG pins the test account, destination, unique customer-to-account mapping and six prices. STRIPE_TEST_API can only read controlled records for account, destination, snapshot, customer, checkout session, subscription, invoice, payment intent, charge, refund and balance transactions. Requests stay on service bindings. No redirects are followed.

This test profile uses version `2025-02-24.acacia`, a connected-account event, a single complete USD invoice line and explicit purchase metadata. It is intentionally strict. The [event list](../../crates/gateway/test/stripe-runtime.mjs) includes refusal cases. Disputes, failed refunds, aggregate balance notices, partial lists and unresolved linkages do not authorize a grant. A `charge.refunded` notice that lists several refunds is accepted once their own notices have recorded all of them. Real API version, metadata propagation, history after plan changes, partial or disputed refunds, tax and settlement export still require isolated processor proof.

A failed assertion stops the run. The finally block closes Miniflare and removes the temporary database and checkpoint. If the runner is interrupted, stop its workers first and discard the isolated runner volume. Keep only the redacted status lines. Do not retain ticket values, keys, raw payloads or SQLite. No remote resource exists to remove. A missing required binding, a public-only route or an unexpected movement ends the exercise. Engineering retains destination setup and release control.
