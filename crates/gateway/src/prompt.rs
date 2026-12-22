//! What `/v1/chat` accepts, and Gannet's own bound on it. Pure: no storage, no network.
//!
//! A prompt carries `messages` and an output limit. Gannet measures its input here and
//! holds money for that bound, so no number a caller sends can authorize spend. The older
//! count-only form names its own input and carries no text. It exists for synthetic runs.

use gannet_core::receipt::RequestKey;
use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize};

/// Text in all messages together, in UTF-8 bytes.
pub const MAX_PROMPT_BYTES: usize = 65_536;
pub const MAX_MESSAGES: usize = 64;
/// Read before parsing. JSON can spend six bytes on one byte of text.
pub const MAX_BODY_BYTES: usize = 8 * MAX_PROMPT_BYTES;

/// PROVISIONAL. No tokenizer is bundled, so each byte of text counts as one token: a
/// byte-level BPE tokenizer never makes more. The allowances cover the supplier's chat
/// template and must be checked against its real one.
const REQUEST_TOKENS: u64 = 64;
const MESSAGE_TOKENS: u64 = 16;

const SHAPE: &str = "Send only request, model, messages and max_output_tokens. Each message needs a role (system, user or assistant) and text content.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speaker {
    System,
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: Speaker,
    pub content: String,
}

/// One accepted chat request, whichever form it came in.
#[derive(Debug)]
pub struct Chat {
    pub request: RequestKey,
    pub model: String,
    /// Gannet's bound for a prompt. The caller's own number in the count-only form.
    pub input_tokens: u64,
    pub max_output_tokens: u64,
    pub messages: Option<Vec<Message>>,
}

/// Why a body was refused. It never repeats what the caller sent.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Json { line: usize, column: usize },
    Shape { line: usize, column: usize },
    Rule(&'static str),
    TooLarge,
}

impl Refused {
    pub fn answer(&self) -> (u16, serde_json::Value) {
        let at = |line, column| format!("{SHAPE} Stopped at line {line}, column {column}.");
        let (status, error, detail) = match *self {
            Refused::Json { line, column } => (400, "invalid_json", at(line, column)),
            Refused::Shape { line, column } => (400, "invalid_prompt", at(line, column)),
            Refused::Rule(rule) => (400, "invalid_prompt", rule.to_owned()),
            Refused::TooLarge => (
                413,
                "prompt_too_large",
                format!(
                    "The limits are {MAX_MESSAGES} messages and {MAX_PROMPT_BYTES} bytes of text."
                ),
            ),
        };
        (
            status,
            serde_json::json!({ "error": error, "detail": detail }),
        )
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PromptForm {
    request: RequestKey,
    model: String,
    messages: Vec<Message>,
    max_output_tokens: u64,
}

/// Field order is part of the stored fingerprint of every earlier request.
#[derive(Deserialize, Serialize)]
struct CountForm {
    request: RequestKey,
    model: String,
    input_tokens: u64,
    max_output_tokens: u64,
}

/// Whether `messages` is there at all, `null` included, so a broken prompt is never
/// mistaken for a bare count.
#[derive(Deserialize)]
struct Form {
    #[serde(default, deserialize_with = "present")]
    messages: bool,
}

fn present<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(d).map(|_| true)
}

pub fn parse(body: &[u8]) -> Result<Chat, Refused> {
    let json = |e: serde_json::Error| Refused::Json {
        line: e.line(),
        column: e.column(),
    };
    let form: Form = serde_json::from_slice(body).map_err(json)?;
    if !form.messages {
        let c: CountForm = serde_json::from_slice(body).map_err(json)?;
        return Ok(Chat {
            request: c.request,
            model: c.model,
            input_tokens: c.input_tokens,
            max_output_tokens: c.max_output_tokens,
            messages: None,
        });
    }
    let p: PromptForm = serde_json::from_slice(body).map_err(|e| Refused::Shape {
        line: e.line(),
        column: e.column(),
    })?;
    let bytes: usize = p.messages.iter().map(|m| m.content.len()).sum();
    if bytes > MAX_PROMPT_BYTES || p.messages.len() > MAX_MESSAGES {
        return Err(Refused::TooLarge);
    }
    if p.messages.iter().any(|m| m.content.trim().is_empty()) {
        return Err(Refused::Rule("Every message needs text."));
    }
    if p.messages.last().is_none_or(|m| m.role != Speaker::User) {
        return Err(Refused::Rule("The last message must be from the user."));
    }
    if p.max_output_tokens == 0 {
        return Err(Refused::Rule("max_output_tokens must be at least 1."));
    }
    Ok(Chat {
        request: p.request,
        model: p.model,
        input_tokens: input_bound(&p.messages),
        max_output_tokens: p.max_output_tokens,
        messages: Some(p.messages),
    })
}

fn input_bound(messages: &[Message]) -> u64 {
    messages.iter().fold(REQUEST_TOKENS, |n, m| {
        n + MESSAGE_TOKENS + m.content.len() as u64
    })
}

impl Chat {
    /// The bytes that identify this request. A repeat of its ID must match them.
    pub fn canonical(&self) -> Vec<u8> {
        let (request, model) = (self.request.clone(), self.model.clone());
        match &self.messages {
            Some(messages) => serde_json::to_vec(&PromptForm {
                request,
                model,
                messages: messages.clone(),
                max_output_tokens: self.max_output_tokens,
            }),
            None => serde_json::to_vec(&CountForm {
                request,
                model,
                input_tokens: self.input_tokens,
                max_output_tokens: self.max_output_tokens,
            }),
        }
        .expect("strings and integers always serialize")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(messages: &str) -> String {
        format!(r#"{{"request":"r","model":"m","messages":{messages},"max_output_tokens":9}}"#)
    }

    fn user(text: &str) -> String {
        serde_json::json!([{ "role": "user", "content": text }]).to_string()
    }

    fn refused(body: &str) -> (u16, String) {
        let (status, body) = parse(body.as_bytes()).expect_err("refused").answer();
        (status, body["error"].as_str().expect("a code").to_owned())
    }

    #[test]
    fn a_prompt_is_measured_in_bytes_not_characters() {
        let chat = parse(prompt(&user("遅い?")).as_bytes()).expect("accepted");
        assert_eq!(chat.input_tokens, 64 + 16 + 7);
        assert_eq!(chat.messages.expect("messages")[0].content, "遅い?");
    }

    #[test]
    fn the_limits_are_inclusive() {
        let at = parse(prompt(&user(&"a".repeat(65_536))).as_bytes()).expect("accepted");
        assert_eq!(at.input_tokens, 64 + 16 + 65_536);
        let too_large = (413, "prompt_too_large".to_owned());
        assert_eq!(refused(&prompt(&user(&"a".repeat(65_537)))), too_large);
        let many = |n: usize| {
            let one = serde_json::json!({ "role": "user", "content": "a" });
            prompt(&serde_json::Value::from(vec![one; n]).to_string())
        };
        assert_eq!(
            parse(many(64).as_bytes()).expect("accepted").input_tokens,
            64 + 64 * 17
        );
        assert_eq!(refused(&many(65)), too_large);
    }

    #[test]
    fn a_count_beside_a_prompt_or_a_null_prompt_is_never_a_count() {
        for body in [
            r#"{"request":"r","model":"m","messages":[{"role":"user","content":"a"}],"input_tokens":1,"max_output_tokens":9}"#,
            r#"{"request":"r","model":"m","messages":null,"input_tokens":1,"max_output_tokens":9}"#,
        ] {
            assert_eq!(refused(body), (400, "invalid_prompt".to_owned()));
        }
    }

    #[test]
    fn a_refusal_never_repeats_the_body() {
        for body in [
            prompt(r#""SECRET""#),
            prompt(r#"[{"role":"SECRET","content":"a"}]"#),
            prompt(r#"[{"role":"user","content":"a","SECRET":1}]"#),
            prompt(r#"[{"role":"assistant","content":"SECRET"}]"#),
            r#"{"request":"r","model":"m","input_tokens":"SECRET","max_output_tokens":9}"#.into(),
            r#"{"messages":"SECRET"#.into(),
        ] {
            let refused = parse(body.as_bytes()).expect_err("refused");
            assert!(!refused.answer().1.to_string().contains("SECRET"));
        }
    }

    /// Requests stored by earlier builds keep their identity.
    #[test]
    fn the_count_form_keeps_its_stored_bytes() {
        let body = r#"{ "max_output_tokens": 2000, "input_tokens": 4000, "model": "m", "request": "r", "note": 1 }"#;
        assert_eq!(
            parse(body.as_bytes()).expect("accepted").canonical(),
            br#"{"request":"r","model":"m","input_tokens":4000,"max_output_tokens":2000}"#
        );
    }
}
