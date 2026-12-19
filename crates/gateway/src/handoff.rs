//! A handoff gives the stored objects to another build of this Worker. The operator first
//! starts this build again with the variable `HANDOFF`. Every operation is then refused
//! except the two checks, so no account or pool changes. Each passing check repeats the
//! variable and releases that object to the next Worker. An answer without it, or with another
//! one, was given while something could still change, and permits nothing.

use js_sys::Reflect;
use serde::{Deserialize, Serialize};
use worker::Env;

use crate::account::Fail;
use crate::system::valid_nonce;

/// The commits whose Worker keeps every billing record that this build stores. Every earlier one
/// takes less for proof about a failed refund, or forgets a name that contradicts it.
const KEEPS_BILLING: &[&str] = &["5e3aa46145d0d6cc1a0f3379438a62ac47ff7b75"];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    /// New for every handoff.
    id: String,
    /// The commit that the next Worker is built from.
    target: String,
}

impl Handoff {
    /// A value that cannot be read refuses everything, the checks included.
    pub fn read(env: &Env) -> Result<Option<Handoff>, Fail> {
        let invalid = || Fail::Http(503, "invalid_handoff");
        let value = Reflect::get(env, &"HANDOFF".into()).map_err(|_| invalid())?;
        if value.is_undefined() {
            return Ok(None);
        }
        value
            .as_string()
            .and_then(|text| serde_json::from_str::<Handoff>(&text).ok())
            .filter(|handoff| valid_nonce(&handoff.id))
            .map(Some)
            .ok_or_else(invalid)
    }

    /// Every operation of an object passes here first. The nonce of a signed call names the
    /// operation that it is for.
    pub fn admit(env: &Env, op: &str, body: &str) -> Result<Option<Handoff>, Fail> {
        #[derive(Deserialize)]
        struct Nonce {
            op: String,
        }
        let Some(handoff) = Handoff::read(env)? else {
            return Ok(None);
        };
        let signed = match op {
            "nonce" => serde_json::from_str::<Nonce>(body)?.op,
            _ => op.to_owned(),
        };
        match signed.as_str() {
            "downgrade/check" | "capacity/guard" => Ok(Some(handoff)),
            _ => Err(Fail::Http(503, "handoff")),
        }
    }

    pub fn keeps_billing(&self) -> bool {
        KEEPS_BILLING.contains(&self.target.as_str())
    }
}
