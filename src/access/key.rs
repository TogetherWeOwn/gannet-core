use std::fmt;

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{AccessError, Invalid, Scope};
use crate::receipt::AccountId;

const PREFIX: &str = "gnt";

/// A key's public id: 24 lowercase hex characters.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct KeyId(String);

impl KeyId {
    pub fn parse(value: &str) -> Result<KeyId, Invalid> {
        if value.len() == 24
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            Ok(KeyId(value.to_owned()))
        } else {
            Err(Invalid("key id"))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A parsed bearer credential. `Debug` never shows the secret.
#[derive(Clone)]
pub struct ApiKey {
    account: AccountId,
    id: KeyId,
    secret: [u8; 32],
}

impl ApiKey {
    /// Parses `gnt.{account}.{key id}.{secret as 64 lowercase hex}`. Any malformed token is `Unauthenticated`.
    pub fn parse(token: &str) -> Result<ApiKey, AccessError> {
        let mut parts = token.split('.');
        let (Some(PREFIX), Some(account), Some(id), Some(secret), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(AccessError::Unauthenticated);
        };
        Ok(ApiKey {
            account: AccountId::parse(account).map_err(|_| AccessError::Unauthenticated)?,
            id: KeyId::parse(id).map_err(|_| AccessError::Unauthenticated)?,
            secret: unhex(secret).ok_or(AccessError::Unauthenticated)?,
        })
    }

    pub fn account(&self) -> &AccountId {
        &self.account
    }

    pub fn id(&self) -> &KeyId {
        &self.id
    }

    pub fn matches(&self, secret_sha256: &[u8]) -> bool {
        let digest = Sha256::digest(self.secret);
        let diff = digest
            .iter()
            .zip(secret_sha256)
            .fold(0, |diff, (a, b)| diff | (a ^ b));
        digest.len() == secret_sha256.len() && std::hint::black_box(diff) == 0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiKey")
            .field("account", &self.account)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// The one-time token handed to the user at issue. Stored nowhere; `Debug` is redacted.
pub struct Token {
    text: String,
    key: ApiKey,
}

impl Token {
    pub fn expose(&self) -> &str {
        &self.text
    }

    pub fn key(&self) -> ApiKey {
        self.key.clone()
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

#[derive(Debug)]
pub struct IssuedKey {
    pub id: KeyId,
    pub scope: Scope,
    pub token: Token,
}

/// A new key and the SHA-256 of its secret, the only form that is stored.
pub fn issue(account: &AccountId, scope: Scope) -> (IssuedKey, [u8; 32]) {
    let id = KeyId(hex(&random::<12>()));
    let secret = random::<32>();
    let key = ApiKey {
        account: account.clone(),
        id: id.clone(),
        secret,
    };
    let text = format!("{PREFIX}.{account}.{id}.{}", hex(&secret));
    let token = Token { text, key };
    (
        IssuedKey { id, scope, token },
        Sha256::digest(secret).into(),
    )
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    if text.len() != 2 * N {
        return None;
    }
    let mut bytes = [0; N];
    let (pairs, _) = text.as_bytes().as_chunks::<2>();
    for (byte, &[high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = digit(high)? << 4 | digit(low)?;
    }
    Some(bytes)
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    bytes
}
