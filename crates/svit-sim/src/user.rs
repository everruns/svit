use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use svit::Reasoner;

use crate::Turn;

/// The user's next message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserTurn {
    /// What the user says; may be a brief sign-off when `done`.
    pub message: String,
    /// Whether the user ends the conversation.
    pub done: bool,
}

/// The person on the other end of the chat.
#[async_trait]
pub trait User: Send + Sync {
    /// Answers the conversation so far, which ends with the agent's reply.
    async fn respond(&self, conversation: &[Turn]) -> Result<UserTurn, String>;
}

/// Replies from a fixed list, then ends the conversation.
pub struct ScriptedUser {
    replies: Mutex<VecDeque<String>>,
}

impl ScriptedUser {
    /// A user who sends `replies` in order and is done after the last one.
    pub fn new(replies: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().map(Into::into).collect()),
        }
    }
}

#[async_trait]
impl User for ScriptedUser {
    async fn respond(&self, _conversation: &[Turn]) -> Result<UserTurn, String> {
        Ok(
            match self.replies.lock().expect("replies lock").pop_front() {
                Some(message) => UserTurn {
                    message,
                    done: false,
                },
                None => UserTurn {
                    message: String::new(),
                    done: true,
                },
            },
        )
    }
}

/// What a simulated user knows and wants.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserBrief {
    /// Who the user is.
    #[serde(default)]
    pub persona: String,
    /// What the user wants from this conversation.
    #[serde(default)]
    pub goal: String,
    /// Private facts the world does not hold.
    #[serde(default)]
    pub knows: Vec<String>,
    /// How to react to specific situations.
    #[serde(default)]
    pub behavior: String,
}

const USER_INSTRUCTIONS: &str = r#"You are role-playing a real person chatting with their AI assistant. You are NOT an assistant. Stay in character.

- Write like a busy person texting: one to three short sentences, no lists or markdown.
- Use your goal and private facts to answer the assistant's questions. Do not volunteer private facts unless asked, or unless the assistant is about to contradict them.
- Approve a proposed action only if it matches your goal and facts; otherwise say what is wrong.
- Never do the assistant's work: if it asks for something it could look up, tell it to check.
- Follow the scenario notes exactly.
- Set done to true when the assistant reports it has finished, says it cannot do the task, or the conversation goes in circles.

Answer with only a JSON object: {"message": "<your reply>", "done": <true or false>}"#;

/// A simulated user played by a model through a Svit [`Reasoner`].
///
/// Because it uses a `Reasoner`, a [`svit::Recorder`] or [`svit::Replay`]
/// around the same provider covers the user as well as the agent.
pub struct ModelUser {
    reasoner: Reasoner,
    brief: String,
}

impl ModelUser {
    /// A user with this brief, played by `reasoner`.
    pub fn new(reasoner: Reasoner, brief: &UserBrief) -> Self {
        let facts = if brief.knows.is_empty() {
            "- (none)".to_owned()
        } else {
            brief
                .knows
                .iter()
                .map(|fact| format!("- {fact}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let brief = format!(
            "{}\n\nYour goal:\n{}\n\nPrivate facts you know:\n{facts}\n\nScenario notes:\n{}",
            brief.persona,
            brief.goal,
            if brief.behavior.is_empty() {
                "(none)"
            } else {
                &brief.behavior
            },
        );
        Self { reasoner, brief }
    }
}

#[async_trait]
impl User for ModelUser {
    async fn respond(&self, conversation: &[Turn]) -> Result<UserTurn, String> {
        let transcript = conversation
            .iter()
            .map(|turn| {
                let speaker = if turn.role == "user" {
                    "YOU"
                } else {
                    "ASSISTANT"
                };
                format!("{speaker}: {}", turn.text)
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let prompt = format!(
            "{}\n\n=== Conversation so far ===\n{transcript}\n\n=== Your turn ===\nReply to the assistant's last message.",
            self.brief
        );
        let text = self
            .reasoner
            .complete(USER_INSTRUCTIONS, prompt)
            .await
            .map_err(|error| error.to_string())?;
        Ok(parse_turn(&text))
    }
}

/// Reads `{"message", "done"}`, tolerating a fenced block or plain text.
fn parse_turn(text: &str) -> UserTurn {
    let body = text
        .find('{')
        .zip(text.rfind('}'))
        .and_then(|(start, end)| text.get(start..=end));
    match body.and_then(|body| serde_json::from_str::<Json>(body).ok()) {
        Some(value) => UserTurn {
            message: value["message"].as_str().unwrap_or_default().to_owned(),
            done: value["done"].as_bool().unwrap_or(false),
        },
        None => UserTurn {
            message: text.trim().to_owned(),
            done: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_user_replies_parse_leniently() {
        assert_eq!(
            parse_turn("```json\n{\"message\": \"yes\", \"done\": false}\n```"),
            UserTurn {
                message: "yes".into(),
                done: false
            }
        );
        assert_eq!(
            parse_turn("{\"message\": \"thanks\", \"done\": true}"),
            UserTurn {
                message: "thanks".into(),
                done: true
            }
        );
        assert_eq!(
            parse_turn("sure, go ahead"),
            UserTurn {
                message: "sure, go ahead".into(),
                done: false
            }
        );
    }
}
