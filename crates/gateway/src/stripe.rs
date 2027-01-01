//! Private test receiver. The only reader is an in-process service binding.
//! No public URL, processor token, write API or network fallback exists here.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use futures_util::StreamExt;
use gannet_core::api::from_wire;
use gannet_core::billing::{
    ChargeRead, Error, Event, Names, Notification, Proof, RefundSeen, Returns, StripeLink,
};
use gannet_core::catalog::PRICE_VERSION;
use gannet_core::money::Amount;
use gannet_core::plan::TierId;
use gannet_core::receipt::AccountId;
use serde::Deserialize;
use serde_json::{Value, json};
use worker::{Env, Fetcher, Method, Request, RequestInit, RequestRedirect, Response};

use crate::account::Fail;
use crate::{Gate, error, inventory, signing_key, synthetic, system};

pub const PATH: &str = "/webhooks/stripe/test/v1";
const VERSION: &str = "2025-02-24.acacia";
const MAX_BODY: usize = 262_144;
const CENT: u64 = 10_000_000_000;
/// How often one delivery is read again because another one changed what the account knows.
const READS: usize = 4;

/// Each of these can be the last change that ends a purchase without payment.
const CLOSING: &[&str] = &[
    "checkout.session.expired",
    "checkout.session.async_payment_failed",
    "customer.subscription.updated",
    "customer.subscription.deleted",
    "invoice.payment_failed",
    "invoice.voided",
    "invoice.marked_uncollectible",
    "payment_intent.payment_failed",
    "payment_intent.canceled",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    sandbox: String,
    destination: String,
    customers: BTreeMap<String, AccountId>,
    prices: BTreeMap<TierId, String>,
}

fn id(value: &str, prefix: &str) -> bool {
    value.len() <= 96
        && value.strip_prefix(prefix).is_some_and(|s| {
            !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
}

impl Config {
    fn read(env: &Env) -> Option<Self> {
        let config: Self =
            from_wire(env.var("STRIPE_TEST_CONFIG").ok()?.to_string().as_bytes()).ok()?;
        (synthetic(env)
            && id(&config.sandbox, "acct_")
            && id(&config.destination, "we_")
            && config.prices.len() == 6
            && config.prices.values().all(|p| id(p, "price_"))
            && config.prices.values().collect::<BTreeSet<_>>().len() == 6
            && !config.customers.is_empty()
            && config.customers.keys().all(|c| id(c, "cus_"))
            && config.customers.values().collect::<BTreeSet<_>>().len() == config.customers.len())
        .then_some(config)
    }

    fn accepts(&self, link: &StripeLink) -> bool {
        link.sandbox == self.sandbox
            && self.customers.get(&link.customer) == Some(&link.account)
            && link.tier.and_then(|t| self.prices.get(&t)) == link.price.as_ref()
    }
}

pub fn check_route(env: &Env, link: &StripeLink) -> Result<(), Fail> {
    if !Config::read(env).is_some_and(|cfg| cfg.accepts(link)) {
        return Err(Fail::Http(409, "wrong_stripe_route"));
    }
    Ok(())
}

// The timestamp and the exact UTF-8 bytes after the dot are authenticated.
// Accept multiple v1 signatures during rotation but never two timestamps.
fn signed(header: &str, body: &str, now: u64, keys: &[String]) -> bool {
    let mut time = None;
    let mut signatures = Vec::new();
    for field in header.split(',') {
        let Some((kind, value)) = field.trim().split_once('=') else {
            return false;
        };
        if kind == "t" {
            if time.replace(value).is_some() {
                return false;
            }
        } else if kind == "v1" && value.len() == 64 {
            signatures.push(value);
        }
    }
    let Some(timestamp) = time else { return false };
    let Ok(seconds) = timestamp.parse::<u64>() else {
        return false;
    };
    if !timestamp.bytes().all(|b| b.is_ascii_digit()) || now.abs_diff(seconds) > 300 {
        return false;
    }
    let message = format!("{timestamp}.{body}");
    keys.iter().any(|key| {
        signatures
            .iter()
            .any(|s| system::verify(key.as_bytes(), &message, s))
    })
}

#[derive(Clone, Copy, Debug)]
enum Reject {
    Disabled,
    Signature,
    Malformed,
    Mismatch,
    Unavailable,
}

type Check<T> = Result<T, Reject>;

fn require(condition: bool) -> Check<()> {
    condition.then_some(()).ok_or(Reject::Mismatch)
}

async fn read_body(req: &mut Request) -> Check<String> {
    let mut stream = req.stream().map_err(|_| Reject::Malformed)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| Reject::Malformed)?;
        if chunk.len() > MAX_BODY - bytes.len() {
            return Err(Reject::Malformed);
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| Reject::Malformed)
}

pub async fn receive(mut req: Request, env: Env) -> worker::Result<Response> {
    answer(handle(&mut req, env).await)
}

fn answer(result: Check<()>) -> worker::Result<Response> {
    let result = match result {
        Ok(()) => crate::json(200, &json!({"received":true})),
        Err(Reject::Disabled) => error(404, "no_route"),
        Err(Reject::Signature) => error(401, "invalid_signature"),
        Err(Reject::Malformed) => error(400, "invalid_event"),
        Err(Reject::Mismatch) => error(409, "reconcile_purchase"),
        Err(Reject::Unavailable) => error(503, "retry_delivery"),
    };
    let mut response = result?;
    response.headers_mut().set("cache-control", "no-store")?;
    Ok(response)
}

/// The processor's records, read for one notice.
struct Api<'a> {
    service: Fetcher,
    /// Where the answers are kept, once the purchase is known.
    purchase: Option<(&'a Gate, StripeLink, Returns)>,
    /// What needs no keeping any more. The processor repeats the notice itself.
    kept: RefCell<BTreeMap<String, RefundSeen>>,
    /// The refunds in the notice itself. They may be older than every record.
    told: Vec<Value>,
    /// The last answer about each refund, or null once two answers contradicted each other.
    refunds: RefCell<BTreeMap<String, Value>>,
    /// Every answer about a refund, in the order of the reads.
    answers: RefCell<Vec<Value>>,
    /// What the account knows about the refunds of this purchase.
    known: BTreeMap<String, RefundSeen>,
    /// What the transactions' own records proved, by refund.
    proven: RefCell<BTreeMap<String, Proof>>,
}

impl<'a> Api<'a> {
    fn new(env: &Env, told: &[Value]) -> Check<Self> {
        Ok(Api {
            service: env
                .service("STRIPE_TEST_API")
                .map_err(|_| Reject::Disabled)?,
            purchase: None,
            kept: RefCell::default(),
            told: told.to_vec(),
            refunds: RefCell::default(),
            answers: RefCell::default(),
            known: BTreeMap::new(),
            proven: RefCell::default(),
        })
    }

    /// Stores what was said about refunds before anything else is read. A later record can say less
    /// or something else, and nobody repeats the first one if this process ends in between.
    async fn keep(&self) -> Check<()> {
        let Some((gate, link, since)) = &self.purchase else {
            return Ok(());
        };
        let refunds = self.seen(link);
        if refunds == *self.kept.borrow() {
            return Ok(());
        }
        let read = ChargeRead {
            since: *since,
            returned: since.total,
            refunds: refunds.clone(),
            complete: false,
            proven: BTreeMap::new(),
        };
        // Without a delivery the account keeps the read and refuses the rest.
        require(apply(gate, link, None, read).await?.status_code() == 409)?;
        self.kept.replace(refunds);
        Ok(())
    }

    async fn get(&self, path: &str) -> Check<Value> {
        self.keep().await?;
        let mut init = RequestInit::new();
        init.with_redirect(RequestRedirect::Manual);
        let mut response = self
            .service
            .fetch(
                format!("https://stripe-test.internal/v1/{path}"),
                Some(init),
            )
            .await
            .map_err(|_| Reject::Unavailable)?;
        match response.status_code() {
            200 => {}
            404 => return Err(Reject::Mismatch),
            _ => return Err(Reject::Unavailable),
        }
        let bytes = response.bytes().await.map_err(|_| Reject::Unavailable)?;
        require(bytes.len() <= MAX_BODY)?;
        from_wire(&bytes).map_err(|_| Reject::Mismatch)
    }

    async fn sandbox(&self, config: &Config) -> Check<()> {
        let account = self.get("account").await?;
        fields(&account, json!({"object":"account","id":config.sandbox}))
    }

    async fn object(&self, path: &str, kind: &str, key: &str) -> Check<Value> {
        let record = self.get(&format!("{path}/{key}")).await?;
        fields(&record, json!({"object":kind,"id":key,"livemode":false}))?;
        Ok(record)
    }

    /// A refund's own record.
    async fn refund(&self, key: &str) -> Check<Value> {
        let refund = self.object("refunds", "refund", key).await?;
        self.witness(&refund)?;
        Ok(refund)
    }

    /// Keeps every row of an answer, also those behind a row that ends the read.
    fn hear(&self, rows: &[Value]) {
        self.answers.borrow_mut().extend_from_slice(rows);
    }

    /// Every answer about a refund has to follow from the notice and from the earlier answers,
    /// wherever it was read. After a contradiction no later answer counts for this notice.
    fn witness(&self, refund: &Value) -> Check<()> {
        self.answers.borrow_mut().push(refund.clone());
        let same = |earlier: &Value, field| earlier.get(field) == refund.get(field);
        // A refund that stands can still fail and gain a transaction. An amount, a failure and a
        // named transaction are final.
        let follows = |earlier: &Value| {
            same(earlier, "amount")
                && (!has_failed(earlier) || same(earlier, "status"))
                && [OUT, BACK]
                    .iter()
                    .all(|f| earlier[*f].is_null() || same(earlier, f))
        };
        let mut refunds = self.refunds.borrow_mut();
        let last = refunds
            .entry(name(&refund["id"], "re_")?.to_owned())
            .or_insert_with(|| refund.clone());
        // The records of a failed refund do not change at all. The notice may still lack a field.
        let agrees = follows(last)
            && (!has_failed(last) || (same(last, OUT) && same(last, BACK)))
            && self
                .told
                .iter()
                .filter(|told| told["id"] == refund["id"])
                .all(follows);
        *last = if agrees { refund.clone() } else { Value::Null };
        require(agrees)
    }

    /// What the notice and every answer said about the refunds of this purchase, contradictions
    /// included. A row that belongs to another purchase says nothing here.
    fn seen(&self, link: &StripeLink) -> BTreeMap<String, RefundSeen> {
        let mut refunds = BTreeMap::new();
        for refund in self.told.iter().chain(self.answers.borrow().iter()) {
            let named = |field| -> Names {
                let name = name(&refund[field], "txn_").ok();
                name.map(str::to_owned).into_iter().collect()
            };
            let (Ok(id), Ok(amount)) = (
                name(&refund["id"], "re_"),
                refund_of(refund, link).and_then(amount),
            ) else {
                continue;
            };
            let said = RefundSeen {
                amount,
                failed: has_failed(refund),
                out: named(OUT),
                back: named(BACK),
            };
            refunds
                .entry(id.to_owned())
                .or_insert_with(|| said.clone())
                .add(&said, &Proof::default());
        }
        refunds
    }

    /// Refunds that an API answer (not the notice alone) still reported as standing,
    /// mapped to their amount when every source agreed on one amount for that ID.
    fn standing(&self, link: &StripeLink) -> BTreeMap<String, Amount> {
        let mut amounts: BTreeMap<String, Option<Amount>> = BTreeMap::new();
        let mut standing = BTreeSet::new();
        for (from_api, refund) in self
            .told
            .iter()
            .map(|refund| (false, refund))
            .chain(self.answers.borrow().iter().map(|refund| (true, refund)))
        {
            let Ok(id) = name(&refund["id"], "re_") else {
                continue;
            };
            let amt = refund_of(refund, link).and_then(amount).ok();
            amounts
                .entry(id.to_owned())
                .and_modify(|prev| {
                    if *prev != amt {
                        *prev = None;
                    }
                })
                .or_insert(amt);
            if from_api && is_standing(refund) {
                standing.insert(id.to_owned());
            }
        }
        standing
            .into_iter()
            .filter_map(|id| Some((id.clone(), (*amounts.get(&id)?)?)))
            .collect()
    }

    /// Looks for the owner of every name that was not proven for its refund. Only a name with
    /// another owner is taken out. False means that a record could not be read now.
    async fn attribute(&self, refunds: &mut BTreeMap<String, RefundSeen>) -> bool {
        let mut read = true;
        for (id, seen) in refunds {
            let mut proof = self.proven.borrow_mut().remove(id).unwrap_or_default();
            let known = self.known.get(id);
            for (field, named, known, own, foreign) in [
                (
                    OUT,
                    &mut seen.out,
                    known.map(|k| &k.out),
                    &proof.out,
                    &mut proof.not_out,
                ),
                (
                    BACK,
                    &mut seen.back,
                    known.map(|k| &k.back),
                    &proof.back,
                    &mut proof.not_back,
                ),
            ] {
                let all: Names = named
                    .iter()
                    .chain(known.into_iter().flatten())
                    .cloned()
                    .collect();
                for transaction in all.difference(own) {
                    match belongs_elsewhere(self, id, field, transaction).await {
                        Ok(()) => {
                            named.remove(transaction);
                            foreign.insert(transaction.clone());
                        }
                        Err(reject) => read &= !matches!(reject, Reject::Unavailable),
                    }
                }
            }
            self.proven.borrow_mut().insert(id.clone(), proof);
        }
        read
    }
}

/// The refunds that a record, a list or a notice shows.
fn refunds_in(record: &Value) -> &[Value] {
    let list = match record["object"].as_str() {
        Some("refund") => return std::slice::from_ref(record),
        Some("list") => record,
        _ => &record["refunds"],
    };
    list["data"].as_array().map_or(&[], Vec::as_slice)
}

fn fields(record: &Value, expected: Value) -> Check<()> {
    let fields = expected.as_object().ok_or(Reject::Mismatch)?;
    require(
        fields
            .iter()
            .all(|(name, value)| record.get(name) == Some(value)),
    )
}

fn name<'a>(value: &'a Value, prefix: &str) -> Check<&'a str> {
    value
        .as_str()
        .filter(|v| id(v, prefix))
        .ok_or(Reject::Mismatch)
}

fn amount(cents: u64) -> Check<Amount> {
    Amount::from_pico(cents.checked_mul(CENT).ok_or(Reject::Mismatch)?)
        .map_err(|_| Reject::Mismatch)
}

async fn handle(req: &mut Request, env: Env) -> Check<()> {
    if req.method() != Method::Post || req.url().map_err(|_| Reject::Malformed)?.query().is_some() {
        return Err(Reject::Disabled);
    }
    let config = Config::read(&env).ok_or(Reject::Disabled)?;
    let api = Api::new(&env, &[])?;
    let primary = signing_key(&env, "STRIPE_TEST_KEY").ok_or(Reject::Disabled)?;
    let mut keys = vec![primary];
    keys.extend(signing_key(&env, "STRIPE_TEST_PREVIOUS_KEY"));
    if keys.iter().any(|k| {
        !k.starts_with("whsec_")
            || ["SYSTEM_KEY", "BILLING_OWNER_KEY", "WEB_KEY"]
                .iter()
                .any(|role| signing_key(&env, role).as_ref() == Some(k))
    }) {
        return Err(Reject::Disabled);
    }
    let header = req
        .headers()
        .get("stripe-signature")
        .ok()
        .flatten()
        .ok_or(Reject::Signature)?;
    let body = read_body(req).await?;
    if !signed(
        &header,
        &body,
        worker::Date::now().as_millis() / 1000,
        &keys,
    ) {
        return Err(Reject::Signature);
    }
    let event: Value = from_wire(body.as_bytes()).map_err(|_| Reject::Malformed)?;
    fields(
        &event,
        json!({"object":"event","account":config.sandbox,"api_version":VERSION,"livemode":false}),
    )?;
    let event_id = name(&event["id"], "evt_")?;
    let kind = event["type"].as_str().ok_or(Reject::Malformed)?;
    let snapshot = &event["data"]["object"];
    require(snapshot["livemode"] == false)?;
    api.sandbox(&config).await?;
    let endpoint = api
        .object("webhook_endpoints", "webhook_endpoint", &config.destination)
        .await?;
    fields(
        &endpoint,
        json!({"api_version":VERSION,"status":"enabled","url":format!("https://billing.internal{PATH}")}),
    )?;
    require(
        endpoint["enabled_events"]
            .as_array()
            .is_some_and(|v| v.iter().any(|k| k == kind)),
    )?;
    // Delivery counters can change while a retry is in flight. Compare the
    // immutable snapshot and identity instead of mutable transport fields.
    let recorded = api.object("events", "event", event_id).await?;
    let created = event["created"].as_u64().ok_or(Reject::Mismatch)?;
    fields(
        &recorded,
        json!({"account":config.sandbox,"api_version":VERSION,"type":kind,"created":created}),
    )?;
    require(recorded["data"]["object"] == *snapshot)?;
    let metadata = &snapshot["metadata"];
    let account: AccountId =
        serde_json::from_value(metadata["gannet_account"].clone()).map_err(|_| Reject::Mismatch)?;
    let key = metadata["gannet_order"].as_str().ok_or(Reject::Mismatch)?;
    require(config.customers.values().any(|id| id == &account))?;
    let stub = env
        .durable_object("ACCOUNT")
        .and_then(|ns| ns.get_by_name(account.as_str()))
        .map_err(|_| Reject::Unavailable)?;
    let gate = Gate {
        env,
        stub,
        account,
        authorization: None,
    };
    deliver(&config, &gate, key, (Some(event_id), kind), snapshot).await
}

/// Reads the returns of one order again without a notice. A notice can get lost, and the processor
/// stops repeating it. The caller only names the order, so nothing but the processor's own records
/// can change the account. They take the same way as they do for a notice.
pub async fn recheck(gate: &Gate, body: &str) -> worker::Result<Response> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Order {
        key: String,
    }
    match from_wire::<Order>(body.as_bytes()) {
        Ok(order) => answer(read_again(gate, &order.key).await),
        Err(_) => error(400, "invalid_recheck"),
    }
}

async fn read_again(gate: &Gate, key: &str) -> Check<()> {
    let config = Config::read(&gate.env).ok_or(Reject::Disabled)?;
    let mut api = Api::new(&gate.env, &[])?;
    api.sandbox(&config).await?;
    let (link, _, _, since, ..) = purchase(gate, key).await?;
    api.purchase = Some((gate, link.clone(), since));
    let charge = api.object("charges", "charge", &link.charge).await?;
    api.hear(refunds_in(&charge));
    let list = api.get(&format!("charges/{}/refunds", link.charge)).await?;
    api.hear(refunds_in(&list));
    api.keep().await?;
    // A refund that stands has its own event. After that the charge has to be explained completely.
    for refund in list["data"].as_array().ok_or(Reject::Mismatch)? {
        if refund["status"] == "succeeded" {
            deliver(&config, gate, key, (None, "refund.updated"), refund).await?;
        }
    }
    deliver(&config, gate, key, (None, "charge.refunded"), &charge).await
}

async fn apply(
    gate: &Gate,
    link: &StripeLink,
    delivery: Option<Notification>,
    read: ChargeRead,
) -> Check<Response> {
    let input = serde_json::to_string(&(link, delivery, read)).map_err(|_| Reject::Malformed)?;
    let response = inventory::dispatch(gate, "stripe/apply", input)
        .await
        .map_err(|_| Reject::Unavailable)?;
    if response.status_code() >= 500 {
        return Err(Reject::Unavailable);
    }
    Ok(response)
}

/// Reads the purchase until nothing else changes it in the meantime.
async fn deliver(
    config: &Config,
    gate: &Gate,
    key: &str,
    notice: (Option<&str>, &str),
    snapshot: &Value,
) -> Check<()> {
    for _ in 0..READS {
        let mut api = Api::new(&gate.env, refunds_in(snapshot))?;
        if settle(&mut api, config, gate, key, notice, snapshot).await? {
            return Ok(());
        }
    }
    Err(Reject::Unavailable)
}

/// What the account has registered and knows about one order.
type Purchase = (
    StripeLink,
    Option<u64>,
    Option<(TierId, u64)>,
    Returns,
    BTreeMap<String, RefundSeen>,
    bool,
    BTreeMap<String, Amount>,
);

async fn purchase(gate: &Gate, key: &str) -> Check<Purchase> {
    gate.call("stripe/link", &key).await.map_err(|e| {
        if e.status >= 500 {
            Reject::Unavailable
        } else {
            Reject::Mismatch
        }
    })
}

/// Reads the purchase once and applies what it shows. False means that the account learned
/// of another return in the meantime, so this read may be older than what it knows.
async fn settle<'a>(
    api: &mut Api<'a>,
    config: &Config,
    gate: &'a Gate,
    key: &str,
    (event_id, kind): (Option<&str>, &str),
    snapshot: &Value,
) -> Check<bool> {
    let (link, paid_seats, unpaid, since, known, reread, failures) = purchase(gate, key).await?;
    require(config.accepts(&link) && link.account == gate.account && link.key == key)?;
    api.known = known;
    if api.purchase.is_none() {
        api.kept.replace(api.seen(&link));
    }
    api.purchase = Some((gate, link.clone(), since));
    let expected = Expected {
        paid: paid_seats,
        unpaid: match unpaid {
            Some((tier, seats)) => {
                let price = config.prices.get(&tier).ok_or(Reject::Mismatch)?;
                Some((price.as_str(), seats))
            }
            None => None,
        },
        since,
        reread,
    };
    let observed = reconcile(api, &link, kind, snapshot, expected).await;
    let (change, returned, complete) = match observed {
        Ok(Some(observed)) => observed,
        Ok(None) => return Ok(true),
        // The charge was not read, so nothing is known to have changed on it.
        Err(reject) => (Err(reject), since.total, false),
    };
    let mut refunds = api.seen(&link);
    let attributed = api.attribute(&mut refunds).await;
    for (id, amt) in api.standing(&link) {
        if failures.get(&id) == Some(&amt)
            && let Some(seen) = refunds.get_mut(&id)
        {
            seen.failed = false;
        }
    }
    // The account must learn of a return, and of everything that was said about a refund, even
    // when the event cannot be used.
    let (event, rejected) = match change {
        Ok(event) => (Some(event), None),
        Err(reject) if refunds.is_empty() && returned <= since.total => return Err(reject),
        Err(reject) => (None, Some(reject)),
    };
    let read = ChargeRead {
        since,
        returned,
        refunds,
        complete,
        proven: api.proven.take(),
    };
    let delivery = event.map(|event| Notification {
        account: link.account.clone(),
        currency: "USD".into(),
        price_version: PRICE_VERSION.into(),
        // Without a notice the result names itself, so the same result counts once.
        delivery: match (event_id, &event) {
            (Some(id), _) => id.to_owned(),
            (None, Event::Refund { refund, .. }) => format!("recheck_{refund}"),
            (None, Event::RefundFailed { refund, .. }) => format!("recheck_failed_{refund}"),
            (None, _) => format!("recheck_{}", link.charge),
        },
        event,
        clock_ms: None,
    });
    let mut response = apply(gate, &link, delivery, read).await?;
    if response.status_code() == 409 {
        let body: Value = response.json().await.map_err(|_| Reject::Unavailable)?;
        if body["error"] == Error::Stale.code() {
            return Ok(false);
        }
    }
    if let Some(reject) = rejected {
        return Err(reject);
    }
    match response.status_code() {
        200 => Ok(true),
        _ if !attributed => Err(Reject::Unavailable),
        _ => Err(Reject::Mismatch),
    }
}

fn metadata(record: &Value, link: &StripeLink) -> Check<()> {
    fields(
        &record["metadata"],
        json!({
            "gannet_account":link.account, "gannet_order":link.key, "price_version":PRICE_VERSION
        }),
    )
}

fn single(list: &Value) -> Check<&Value> {
    fields(list, json!({"object":"list","has_more":false}))?;
    match list["data"].as_array().map(Vec::as_slice) {
        Some([row]) => Ok(row),
        _ => Err(Reject::Mismatch),
    }
}

/// What the account expects of this purchase. The subscription must show the paid seats
/// once it is paid, or the unpaid ones once it ends unpaid. Neither applies to a closed
/// order.
struct Expected<'a> {
    paid: Option<u64>,
    unpaid: Option<(&'a str, u64)>,
    since: Returns,
    /// The refunds have to be read again, whatever the charge shows.
    reread: bool,
}

fn price(item: &Value, price: Option<&str>) -> Check<()> {
    match price {
        Some(key) => fields(
            &item["price"],
            json!({
                "object":"price", "id":key, "type":"recurring", "livemode":false, "currency":"usd"
            }),
        ),
        None => require(item.get("price") == Some(&Value::Null)),
    }
}

fn invoice_line(invoice: &Value, link: &StripeLink, cents: u64) -> Check<()> {
    let line = single(&invoice["lines"])?;
    fields(
        line,
        json!({
            "object":"line_item","id":link.line,"invoice":link.invoice,
            "quantity":link.quantity,"subscription":link.subscription,
            "currency":"usd","amount":cents,"livemode":false
        }),
    )?;
    metadata(line, link)?;
    price(line, link.price.as_deref())
}

fn plan_item(subscription: &Value, key: Option<&str>, seats: u64) -> Check<()> {
    let item = single(&subscription["items"])?;
    fields(item, json!({"object":"subscription_item","quantity":seats}))?;
    price(item, key)
}

async fn validate_purchase(
    api: &Api<'_>,
    link: &StripeLink,
    cents: u64,
    paid_seats: Option<u64>,
    issuing: bool,
) -> Check<(Value, Option<Value>)> {
    let customer = api.object("customers", "customer", &link.customer).await?;
    require(customer["metadata"]["gannet_account"] == link.account.as_str())?;
    let session = api
        .object("checkout/sessions", "checkout.session", &link.checkout)
        .await?;
    metadata(&session, link)?;
    fields(
        &session,
        json!({
            "customer":link.customer,"client_reference_id":link.key,"currency":"usd",
            "invoice":link.invoice,"subscription":link.subscription,
            "amount_total":cents,"mode":if link.tier.is_some() {"subscription"} else {"payment"}
        }),
    )?;
    // A subscription session can leave the intent on the invoice only.
    require(
        session["payment_intent"] == link.intent
            || (link.subscription.is_some() && session.get("payment_intent") == Some(&Value::Null)),
    )?;
    let Some(sub) = &link.subscription else {
        return Ok((session, None));
    };
    let subscription = api.object("subscriptions", "subscription", sub).await?;
    fields(
        &subscription,
        json!({"customer":link.customer,"currency":"usd"}),
    )?;
    if let Some(seats) = paid_seats {
        require(subscription["latest_invoice"] == link.invoice)?;
        metadata(&subscription, link)?;
        if issuing {
            require(subscription["status"] == "active")?;
        }
        plan_item(&subscription, link.price.as_deref(), seats)?;
    }
    Ok((session, Some(subscription)))
}

/// A decline, an expired session and an uncollectible invoice can each still be
/// followed by a payment. A void invoice with a canceled intent cannot. Only then
/// does a purchase end unpaid, and any record that shows money is a mismatch.
async fn ended_unpaid(
    api: &Api<'_>,
    link: &StripeLink,
    (session, subscription): &(Value, Option<Value>),
    invoice: &Value,
    intent: &Value,
    unpaid: Option<(&str, u64)>,
) -> Check<bool> {
    if !matches!(session["status"].as_str(), Some("expired" | "complete"))
        || invoice["status"] != "void"
        || intent["status"] != "canceled"
    {
        return Ok(false);
    }
    fields(session, json!({"payment_status":"unpaid"}))?;
    fields(invoice, json!({"paid":false,"amount_paid":0}))?;
    fields(intent, json!({"amount_received":0}))?;
    match intent.get("latest_charge") {
        Some(Value::Null) => {}
        Some(id) => {
            let charge = api.object("charges", "charge", name(id, "ch_")?).await?;
            fields(
                &charge,
                json!({"payment_intent":link.intent,"paid":false,"amount_captured":0}),
            )?;
        }
        None => return Err(Reject::Mismatch),
    }
    match (subscription, unpaid) {
        (Some(subscription), Some((_, 0))) => Ok(matches!(
            subscription["status"].as_str(),
            Some("canceled" | "incomplete_expired")
        )),
        (Some(subscription), Some((price, seats))) => {
            plan_item(subscription, Some(price), seats).map(|()| true)
        }
        _ => Ok(true),
    }
}

fn refund_of(refund: &Value, link: &StripeLink) -> Check<u64> {
    metadata(refund, link)?;
    fields(
        refund,
        json!({"object":"refund","payment_intent":link.intent,"charge":link.charge,"currency":"usd"}),
    )?;
    let cents = refund["amount"].as_u64().ok_or(Reject::Mismatch)?;
    require(cents > 0 && cents <= link.amount.pico() / CENT)?;
    Ok(cents)
}

fn has_failed(refund: &Value) -> bool {
    matches!(refund["status"].as_str(), Some("failed" | "canceled"))
}

fn is_standing(refund: &Value) -> bool {
    matches!(
        refund["status"].as_str(),
        Some("succeeded" | "pending" | "requires_action")
    )
}

/// The transaction that took a refund's money, and the one that brought it back.
const OUT: &str = "balance_transaction";
const BACK: &str = "failure_balance_transaction";

/// One movement of the processor's balance that belongs to a refund. It carries no fee.
async fn movement(api: &Api<'_>, refund: &Value, field: &str, kind: &str, cents: i64) -> Check<()> {
    let transaction = name(&refund[field], "txn_")?;
    let record = api
        .object("balance_transactions", "balance_transaction", transaction)
        .await?;
    fields(
        &record,
        json!({"type":kind,"currency":"usd","source":refund["id"],
        "amount":cents,"fee":0,"net":cents}),
    )?;
    let mut proven = api.proven.borrow_mut();
    let proof = proven
        .entry(name(&refund["id"], "re_")?.to_owned())
        .or_default();
    let names = match field {
        OUT => &mut proof.out,
        _ => &mut proof.back,
    };
    names.insert(transaction.to_owned());
    Ok(())
}

/// Passes only if a transaction that was named for this refund belongs to something else. Its own
/// record has to name an owner that can have such a transaction, and the record of that owner has
/// to name the transaction. An unfamiliar source or type proves no other owner. No record, or one
/// that cannot be read, says nothing.
async fn belongs_elsewhere(
    api: &Api<'_>,
    refund: &str,
    field: &str,
    transaction: &str,
) -> Check<()> {
    let record = api
        .object("balance_transactions", "balance_transaction", transaction)
        .await?;
    let (path, kind, prefix, named) = match record["type"].as_str() {
        Some("charge") => ("charges", "charge", "ch_", OUT),
        Some("refund") => ("refunds", "refund", "re_", OUT),
        Some("refund_failure") => ("refunds", "refund", "re_", BACK),
        _ => return Err(Reject::Mismatch),
    };
    let owner = name(&record["source"], prefix)?;
    require((owner, named) != (refund, field))?;
    let owner = api.object(path, kind, owner).await?;
    fields(&owner, json!({named:transaction}))
}

async fn refund_event(
    api: &Api<'_>,
    link: &StripeLink,
    snapshot: &Value,
    refunded: u64,
) -> Check<Event> {
    let refund_id = name(&snapshot["id"], "re_")?;
    let refund = api.refund(refund_id).await?;
    fields(
        snapshot,
        json!({"object":"refund","amount":refund["amount"],"currency":"usd",
        "charge":link.charge,"payment_intent":link.intent,"livemode":false}),
    )?;
    let cents = refund_of(&refund, link)?;
    let key = link.key.clone();
    // Only the complete list can say what a failure changed.
    if has_failed(&refund) {
        return Ok(Event::RefundFailed {
            key,
            payment: link.intent.clone(),
            refund: refund_id.to_owned(),
            amount: amount(cents)?,
        });
    }
    require(refund["status"] == "succeeded" && cents <= refunded)?;
    let debit = -i64::try_from(cents).map_err(|_| Reject::Mismatch)?;
    movement(api, &refund, OUT, "refund", debit).await?;
    Ok(Event::Refund {
        key,
        payment: link.intent.clone(),
        refund: refund_id.to_owned(),
        amount: amount(cents)?,
    })
}

/// Reads every refund of the charge and proves how it ended. A partial list proves nothing.
/// Neither does one that lacks a refund known from this notice, or a row that differs from the
/// refund's own record.
async fn refund_list(api: &Api<'_>, link: &StripeLink) -> Check<()> {
    let list = api.get(&format!("charges/{}/refunds", link.charge)).await?;
    api.hear(refunds_in(&list));
    fields(&list, json!({"object":"list","has_more":false}))?;
    let mut listed = BTreeSet::new();
    for row in list["data"].as_array().ok_or(Reject::Mismatch)? {
        let refund_id = name(&row["id"], "re_")?;
        let cents = refund_of(row, link)?;
        api.witness(row)?;
        let refund = api.refund(refund_id).await?;
        let same = |field| row.get(field) == refund.get(field);
        require(refund_of(&refund, link)? == cents && same("status") && same(OUT) && same(BACK))?;
        if has_failed(&refund) {
            reversal(api, &refund, cents).await?;
        } else {
            require(is_standing(&refund))?;
        }
        require(listed.insert(refund_id.to_owned()))?;
    }
    let told = api.told.iter().filter_map(|r| r["id"].as_str());
    let read = api.refunds.borrow();
    let mut known = read.keys().map(String::as_str).chain(told);
    require(known.all(|id| listed.contains(id)))
}

/// Proves how a refund that failed or was canceled got its money back. The processor's balance can
/// show a movement that the records do not name, so it is always asked, and every movement that it
/// shows is kept. Nulls and an empty balance prove nothing, because they read the same while the
/// money is out and nothing shows that yet.
async fn reversal(api: &Api<'_>, refund: &Value, cents: u64) -> Check<()> {
    let refund_id = name(&refund["id"], "re_")?;
    let list = api
        .get(&format!("balance_transactions?source={refund_id}"))
        .await?;
    let mut familiar = true;
    for row in list["data"].as_array().ok_or(Reject::Mismatch)? {
        let own = json!({"object":"balance_transaction","source":refund_id});
        let named = fields(row, own).and_then(|()| name(&row["id"], "txn_"));
        let field = match (row["type"].as_str(), named) {
            (Some("refund"), Ok(_)) => OUT,
            (Some("refund_failure"), Ok(_)) => BACK,
            _ => {
                familiar = false;
                continue;
            }
        };
        let mut moved = refund.clone();
        moved[field] = row["id"].clone();
        api.answers.borrow_mut().push(moved);
    }
    fields(&list, json!({"object":"list","has_more":false}))?;
    require(familiar)?;
    let cents = i64::try_from(cents).map_err(|_| Reject::Mismatch)?;
    movement(api, refund, OUT, "refund", -cents).await?;
    movement(api, refund, BACK, "refund_failure", cents).await
}

/// The event to apply, the return that the charge shows, and whether the complete list of its
/// refunds was read. A larger return counts without the event.
type Observed = (Check<Event>, Amount, bool);

async fn reconcile(
    api: &Api<'_>,
    link: &StripeLink,
    kind: &str,
    snapshot: &Value,
    expected: Expected<'_>,
) -> Check<Option<Observed>> {
    metadata(snapshot, link)?;
    let cents = link.amount.pico() / CENT;
    require(amount(cents)? == link.amount)?;
    let issuing = matches!(kind, "invoice.paid" | "payment_intent.succeeded");
    let closing = CLOSING.contains(&kind);
    let paid_seats = expected.paid.filter(|_| !closing);
    let purchase = validate_purchase(api, link, cents, paid_seats, issuing).await?;
    // Receipt of a session or lifecycle notification never settles an invoice.
    let key = link.key.clone();
    match kind {
        "checkout.session.completed"
        | "checkout.session.async_payment_succeeded"
        | "checkout.session.async_payment_failed"
        | "checkout.session.expired" => {
            fields(
                snapshot,
                json!({"object":"checkout.session","id":link.checkout,
                "customer":link.customer,"invoice":link.invoice,"client_reference_id":key}),
            )?;
            if !closing {
                return Ok(None);
            }
        }
        "customer.subscription.created"
        | "customer.subscription.updated"
        | "customer.subscription.deleted" => {
            require(link.subscription.is_some())?;
            fields(
                snapshot,
                json!({"object":"subscription","id":link.subscription,"customer":link.customer}),
            )?;
            if !closing {
                return Ok(None);
            }
        }
        "invoice.paid"
        | "invoice.payment_failed"
        | "invoice.finalized"
        | "invoice.voided"
        | "invoice.marked_uncollectible" => {
            fields(
                snapshot,
                json!({"object":"invoice","id":link.invoice,"currency":"usd",
                "customer":link.customer,"payment_intent":link.intent,"amount_due":cents}),
            )?;
            invoice_line(snapshot, link, cents)?;
        }
        "payment_intent.succeeded"
        | "payment_intent.processing"
        | "payment_intent.payment_failed"
        | "payment_intent.canceled" => {
            fields(
                snapshot,
                json!({"object":"payment_intent","id":link.intent,
                "invoice":link.invoice,"customer":link.customer,"currency":"usd","amount":cents}),
            )?;
        }
        "charge.updated" | "charge.refunded" => {
            fields(
                snapshot,
                json!({"object":"charge","id":link.charge,"currency":"usd","amount":cents,
                "invoice":link.invoice,"customer":link.customer,"payment_intent":link.intent}),
            )?;
        }
        "refund.created" | "refund.updated" | "refund.failed" => {
            fields(
                snapshot,
                json!({"object":"refund","currency":"usd","charge":link.charge,"payment_intent":link.intent}),
            )?;
        }
        // Unmapped disputes and aggregate balance notifications need separate
        // evidence. They cannot select a purchase or initiate a grant.
        _ => return Err(Reject::Mismatch),
    }
    let invoice = api.object("invoices", "invoice", &link.invoice).await?;
    metadata(&invoice, link)?;
    invoice_line(&invoice, link, cents)?;
    fields(
        &invoice,
        json!({"customer":link.customer, "currency":"usd", "total":cents,
        "amount_due":cents,"payment_intent":link.intent,"subscription":link.subscription}),
    )?;
    let intent = api
        .object("payment_intents", "payment_intent", &link.intent)
        .await?;
    metadata(&intent, link)?;
    fields(
        &intent,
        json!({"customer":link.customer,"currency":"usd","invoice":link.invoice,"amount":cents}),
    )?;
    if closing {
        let ended = ended_unpaid(api, link, &purchase, &invoice, &intent, expected.unpaid).await?;
        match kind {
            // Refuse the delivery so that it repeats until every record is final.
            "checkout.session.expired" => require(ended)?,
            "invoice.voided"
            | "invoice.marked_uncollectible"
            | "invoice.payment_failed"
            | "payment_intent.payment_failed"
            | "payment_intent.canceled" => {
                fields(&invoice, json!({"paid":false,"amount_paid":0}))?;
                require(
                    matches!(
                        invoice["status"].as_str(),
                        Some("open" | "void" | "uncollectible")
                    ) && matches!(
                        intent["status"].as_str(),
                        Some("requires_payment_method" | "canceled")
                    ) && intent["amount_received"] == 0,
                )?;
                // A declined wallet order holds no seat or plan and may recover.
                if !ended && link.subscription.is_some() {
                    return Ok(None);
                }
            }
            _ if !ended => return Ok(None),
            _ => {}
        }
        return Ok(Some((Ok(Event::Failed { key }), Amount::ZERO, false)));
    }
    match kind {
        "invoice.finalized" | "payment_intent.processing" => return Ok(None),
        "invoice.paid" => fields(
            snapshot,
            json!({"paid":true,"status":"paid","amount_paid":cents,"charge":link.charge}),
        )?,
        "payment_intent.succeeded" => fields(
            snapshot,
            json!({"status":"succeeded","amount_received":cents,"latest_charge":link.charge}),
        )?,
        _ => {}
    }
    fields(
        &purchase.0,
        json!({"status":"complete","payment_status":"paid"}),
    )?;
    fields(
        &invoice,
        json!({"paid":true,"status":"paid","charge":link.charge,"amount_paid":cents,"amount_remaining":0}),
    )?;
    fields(
        &intent,
        json!({"status":"succeeded","latest_charge":link.charge,"amount_received":cents}),
    )?;
    let charge = api.object("charges", "charge", &link.charge).await?;
    metadata(&charge, link)?;
    fields(
        &charge,
        json!({"invoice":link.invoice,"customer":link.customer,
        "payment_intent":link.intent,"currency":"usd","amount":cents,"amount_captured":cents,
        "status":"succeeded","paid":true,"captured":true}),
    )?;
    let refunded = charge["amount_refunded"].as_u64().ok_or(Reject::Mismatch)?;
    require(refunded <= cents && charge["refunded"] == (refunded == cents))?;
    let returned = amount(refunded)?;
    let change = paid_event(api, link, kind, snapshot, &charge, refunded).await;
    // A refund that the account can record explains itself. Any other return that differs from
    // what the account knows, and every refund that failed, needs the complete list. An earlier
    // one counts until it is settled. An event that contradicts the processor's records restores
    // nothing.
    let known = [expected.since.total, expected.since.recorded];
    let unexplained = match &change {
        Err(_) | Ok(Event::Refund { .. }) => false,
        Ok(Event::RefundFailed { .. }) => true,
        Ok(Event::Pending { .. }) if kind.starts_with("refund.") => true,
        Ok(_) => {
            known != [returned; 2] || expected.reread || api.seen(link).values().any(|r| r.failed)
        }
    };
    if !unexplained {
        return Ok(Some((change, returned, false)));
    }
    Ok(Some(match refund_list(api, link).await {
        Ok(()) => (change, returned, true),
        Err(reject) => (change.and(Err(reject)), returned, false),
    }))
}

async fn paid_event(
    api: &Api<'_>,
    link: &StripeLink,
    kind: &str,
    snapshot: &Value,
    charge: &Value,
    refunded: u64,
) -> Check<Event> {
    api.hear(refunds_in(charge));
    for refund in refunds_in(charge) {
        api.witness(refund)?;
    }
    let cents = link.amount.pico() / CENT;
    let txn = name(&charge["balance_transaction"], "txn_")?;
    let balance = api
        .object("balance_transactions", "balance_transaction", txn)
        .await?;
    fields(
        &balance,
        json!({"source":link.charge,"type":"charge","currency":"usd","amount":cents}),
    )?;
    let fee = balance["fee"].as_u64().ok_or(Reject::Mismatch)?;
    require(fee <= cents && balance["net"] == cents - fee)?;
    let settled = match balance["status"].as_str() {
        Some("pending") => false,
        Some("available") => true,
        _ => return Err(Reject::Mismatch),
    };
    let key = link.key.clone();
    let payment = link.intent.clone();
    match kind {
        "refund.created" | "refund.updated" | "refund.failed" => {
            refund_event(api, link, snapshot, refunded).await
        }
        "charge.refunded" => match single(&charge["refunds"]) {
            Ok(item) => refund_event(api, link, item, refunded).await,
            // Each refund has its own notice. This one is accepted once they are all in.
            Err(_) => Ok(Event::Pending { key }),
        },
        "charge.updated" => {
            require(settled)?;
            Ok(Event::Settled {
                key,
                payment,
                net: amount(cents - fee)?,
            })
        }
        "invoice.paid" | "payment_intent.succeeded" => Ok(Event::Paid {
            key,
            payment,
            amount: link.amount,
            fee: amount(fee)?,
            settled,
        }),
        _ => Err(Reject::Mismatch),
    }
}
