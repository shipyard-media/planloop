//! The lower price providers charge for the part of a prompt they saw a few minutes ago
//! (planloop#179).
//!
//! Every step of a run sends the whole prompt again: instructions, tools, the conversation and
//! the work so far. Most providers notice by themselves. Claude, and the Qwen models Alibaba
//! serves on OpenRouter, only look where a request has a `cache_control` mark, so requests to
//! those carry up to four, the most Claude takes:
//!
//! 1. after the instructions, which take the tools in with them;
//! 2. after the conversation before the newest message. That message is sent differently in the
//!    next turn (the plan goes in front of it only once), so what a turn stores up to here is
//!    what the next one finds;
//! 3. after the newest message's pictures in the run's first call, then after the round of work
//!    before the last;
//! 4. after everything.
//!
//! Storing costs about a quarter more than plain input and reading a tenth of it, so it pays from
//! the second call within five minutes. Only requests with tools ask for it: a run's own steps,
//! which more of the same follow. A plan or a summary is asked once, and would only cost more.

use serde_json::{json, Value};

use crate::util::fnv_hex;

/// What OpenRouter keeps a conversation with one provider by. Not the conversation's own id.
pub fn session(conv: &str) -> String {
    format!("c{}", fnv_hex(conv.as_bytes()))
}

/// Whether this model's provider has to be asked.
pub fn asks(provider: &str, model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    match provider {
        "anthropic" => true,
        "openrouter" => m.starts_with("anthropic/") || m.strip_prefix("qwen/").is_some_and(hosted),
        _ => false,
    }
}

/// The Qwen models only Alibaba serves: Max, Plus and Flash. Dated snapshots don't take marks,
/// and the open ones run at many providers, most of which store by themselves.
fn hosted(m: &str) -> bool {
    let name = m.split(':').next().unwrap_or(m);
    let parts: Vec<&str> = name.split('-').collect();
    let dated = parts
        .iter()
        .skip(1)
        .any(|p| p.len() >= 2 && p.bytes().all(|b| b.is_ascii_digit()));
    parts.iter().any(|p| matches!(*p, "max" | "plus" | "flash"))
        && !parts.contains(&"next")
        && !dated
}

/// `messages` (OpenAI's shape) with the marks.
pub fn mark(messages: &[Value]) -> Vec<Value> {
    let mut out = messages.to_vec();
    let Some(last) = out.len().checked_sub(1) else {
        return out;
    };
    let works = |m: &Value| m["role"] == "tool" || m["tool_calls"].is_array();
    let work = out.iter().position(works).unwrap_or(out.len());
    let request = out[..work].iter().rposition(|m| m["role"] == "user");
    if out[0]["role"] == "system" {
        set(&mut out[0], None);
    }
    if let Some(r) = request {
        // An empty message can't carry a mark: the one before it does.
        for m in out[..r].iter_mut().rev() {
            if m["role"] == "system" || set(m, None) {
                break;
            }
        }
    }
    let third = if work == out.len() {
        request.and_then(|r| {
            let parts = out[r]["content"].as_array()?;
            let image = parts.iter().rposition(|p| p["type"] == "image_url")?;
            Some((r, Some(image)))
        })
    } else {
        out.iter()
            .rposition(|m| m["tool_calls"].is_array())
            .and_then(|i| i.checked_sub(1))
            .map(|i| (i, None))
    };
    if let Some((i, part)) = third {
        set(&mut out[i], part);
    }
    set(&mut out[last], None);
    out
}

/// Marks a message at `part`, else at its end. False when there's nothing to mark.
fn set(m: &mut Value, part: Option<usize>) -> bool {
    let ephemeral = json!({"type": "ephemeral"});
    match &mut m["content"] {
        Value::String(s) if !s.trim().is_empty() => {
            let text = std::mem::take(s);
            m["content"] = json!([{"type": "text", "text": text, "cache_control": ephemeral}]);
            true
        }
        Value::Array(parts) => {
            let at = part.unwrap_or(parts.len().saturating_sub(1));
            match parts.get_mut(at) {
                Some(p) if p["text"].as_str().is_none_or(|t| !t.trim().is_empty()) => {
                    p["cache_control"] = ephemeral;
                    true
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// A server that names the marks when it refuses a request gets it again without them.
pub fn refused(status: u16, text: &str) -> bool {
    matches!(status, 400 | 422) && (text.contains("cache_control") || text.contains("session_id"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The messages that carry a mark, and at which part.
    fn marked(messages: &[Value]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for (i, m) in mark(messages).iter().enumerate() {
            for (k, p) in m["content"].as_array().into_iter().flatten().enumerate() {
                if p["cache_control"]["type"] == "ephemeral" {
                    out.push((i, k));
                }
            }
        }
        out
    }

    fn m(role: &str, text: &str) -> Value {
        json!({"role": role, "content": text})
    }

    fn call(id: &str) -> Value {
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": id, "type": "function", "function": {"name": "t", "arguments": "{}"}}]})
    }

    fn result(id: &str) -> Value {
        json!({"role": "tool", "tool_call_id": id, "content": "found"})
    }

    #[test]
    fn only_providers_that_have_to_be_asked_are() {
        for (p, m) in [
            ("anthropic", "claude-sonnet-5-6"),
            ("openrouter", "anthropic/claude-haiku-5.5"),
            ("openrouter", "qwen/qwen3.8-flash"),
            ("openrouter", "qwen/qwen3-max"),
            ("openrouter", "qwen/qwen3-coder-plus"),
        ] {
            assert!(asks(p, m), "{p} {m}");
        }
        for (p, m) in [
            ("openai", "gpt-5.6"),
            ("openrouter", "deepseek/deepseek-v4.1-flash"),
            ("openrouter", "google/gemini-3-flash"),
            ("openrouter", "qwen/qwen4-35b-a3b"),
            ("openrouter", "qwen/qwen3.5-flash-02-23"),
            ("openrouter", "qwen/qwen3.8-flash-20260826"),
            ("openrouter", "qwen/qwen3.8-flash-next"),
            ("groq", "qwen/qwen3-max"),
        ] {
            assert!(!asks(p, m), "{p} {m}");
        }
    }

    #[test]
    fn marks_go_where_the_next_request_is_the_same() {
        let mut chat = vec![m("system", "s"), m("user", "hi")];
        assert_eq!(marked(&chat), [(0, 0), (1, 0)]);
        chat.extend([m("assistant", "hello"), m("user", "find it")]);
        assert_eq!(marked(&chat), [(0, 0), (2, 0), (3, 0)]);
        // In the run: the round before the last, and the last.
        chat.extend([call("a"), result("a")]);
        assert_eq!(marked(&chat), [(0, 0), (2, 0), (3, 0), (5, 0)]);
        chat.extend([call("b"), result("b"), result("c")]);
        assert_eq!(marked(&chat), [(0, 0), (2, 0), (5, 0), (8, 0)]);
        // An empty message is passed over.
        let chat = [
            m("system", "s"),
            m("user", "a"),
            m("assistant", ""),
            m("user", "b"),
        ];
        assert_eq!(marked(&chat), [(0, 0), (1, 0), (3, 0)]);
    }

    #[test]
    fn a_new_photo_is_marked_apart_from_the_words_after_it() {
        let photo = json!({"role": "user", "content": [
            {"type": "text", "text": "[Photo a: x.jpg]"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}},
            {"type": "text", "text": "the plan, and what is this?"},
        ]});
        let chat = [
            m("system", "s"),
            m("user", "a"),
            m("assistant", "b"),
            photo.clone(),
        ];
        assert_eq!(marked(&chat), [(0, 0), (2, 0), (3, 1), (3, 2)]);
        let first = [m("system", "s"), photo];
        assert_eq!(marked(&first), [(0, 0), (1, 1), (1, 2)]);
    }

    #[test]
    fn the_words_stay_the_same() {
        let chat = [m("system", "s"), m("user", "hi"), call("a"), result("a")];
        let out = mark(&chat);
        assert_eq!(out[3]["tool_call_id"], "a");
        assert_eq!(out[3]["content"][0]["text"], "found");
        assert_eq!(out[2], chat[2]);
        assert!(mark(&[]).is_empty());
        assert_ne!(session("conv_1"), session("conv_2"));
        assert!(!session("conv_1").contains("conv"));
        assert!(refused(400, "messages.3: cache_control is not permitted"));
        assert!(!refused(400, "context length"));
    }
}
