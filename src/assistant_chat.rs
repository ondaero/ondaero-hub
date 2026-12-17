use crate::py::Object;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};

const MAX_HISTORY: usize = 20;
const MAX_TEXT: usize = 2000;

#[derive(Default)]
pub(crate) struct Chat {
    accounts: HashMap<String, Account>,
}

type Provider = fn(&str) -> Result<String, ()>;

struct Account {
    provider: Provider,
    messages: VecDeque<Value>,
}

impl Chat {
    #[cfg(test)]
    fn provision(&mut self, person: &str, provider: Provider) {
        self.accounts.insert(
            person.to_owned(),
            Account {
                provider,
                messages: VecDeque::new(),
            },
        );
    }

    pub(crate) fn handle(&mut self, person: &str, msg: &Object) -> Option<Value> {
        let request_id = msg
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 80)?;
        let fail = |error| Some(json!({"t":"assistant_chat_result","request_id":request_id,"ok":false,"error":error}));
        let op = msg.get("op").and_then(Value::as_str)?;
        let allowed = ["t", "op", "request_id", "text"];
        if msg.keys().any(|k| !allowed.contains(&k.as_str())) {
            return fail("invalid");
        }
        let Some(account) = self.accounts.get_mut(person) else {
            return fail("not_configured");
        };
        let messages = match op {
            "history" if !msg.contains_key("text") => json!(account.messages),
            "send" => {
                let Some(text) = msg
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty() && text.len() <= MAX_TEXT)
                else {
                    return fail("invalid");
                };
                let Ok(answer) = (account.provider)(text) else {
                    return fail("provider_unavailable");
                };
                if answer.len() > MAX_TEXT {
                    return fail("provider_unavailable");
                }
                account.messages.push_back(json!({"role":"user","text":text}));
                account.messages.push_back(json!({"role":"assistant","text":answer}));
                while account.messages.len() > MAX_HISTORY {
                    account.messages.pop_front();
                }
                json!(account.messages)
            }
            _ => return fail("invalid"),
        };
        Some(json!({"t":"assistant_chat_result","request_id":request_id,"ok":true,"messages":messages}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn message(v: Value) -> Object {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn hosted_mock_is_shared_only_by_the_same_person_and_no_impersonation_is_allowed() {
        let mut chat = Chat::default();
        let calls = |op, text| match text {
            Some(text) => message(json!({"t":"assistant_chat","op":op,"request_id":"test","text":text})),
            None => message(json!({"t":"assistant_chat","op":op,"request_id":"test"})),
        };
        assert_eq!(
            chat.handle("alice", &calls("history", None)).unwrap()["error"],
            "not_configured"
        );
        chat.provision("alice", |text| Ok(format!("mock: {text}")));
        chat.provision("bob", |_| Err(()));
        let sent = chat.handle("alice", &calls("send", Some("question"))).unwrap();
        let paired = chat.handle("alice", &calls("history", None)).unwrap();
        assert_eq!(sent["messages"], paired["messages"]);
        assert_eq!(paired["messages"][1]["text"], "mock: question");
        assert_eq!(
            chat.handle("bob", &calls("history", None)).unwrap()["messages"],
            json!([])
        );
        assert_eq!(
            chat.handle("eve", &calls("history", None)).unwrap()["error"],
            "not_configured"
        );
        let mut spoof = calls("history", None);
        spoof.insert("person_id".into(), json!("alice"));
        assert_eq!(chat.handle("eve", &spoof).unwrap()["error"], "invalid");
        assert_eq!(
            chat.handle("bob", &calls("send", Some("isolated"))).unwrap()["error"],
            "provider_unavailable"
        );
        assert_eq!(
            chat.handle("bob", &calls("history", None)).unwrap()["messages"],
            json!([])
        );
    }
}
