use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct QueuedAttachment {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedPrompt {
    pub id: String,
    pub chat_id: String,
    pub text: String,
    pub created_at: i64,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub priority: String,
    #[serde(default)]
    pub attachments: Vec<QueuedAttachment>,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tg_chat_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tg_message_id: Option<i64>,
}

impl QueuedPrompt {
    pub fn new(chat_id: impl Into<String>, text: impl Into<String>, source: &str) -> Self {
        Self {
            id: format!("q-{}", uuid::Uuid::new_v4().simple()),
            chat_id: chat_id.into(),
            text: text.into(),
            created_at: chrono::Utc::now().timestamp_millis(),
            source: source.to_string(),
            priority: "normal".to_string(),
            attachments: Vec::new(),
            running: false,
            interrupted: false,
            tg_chat_id: None,
            tg_message_id: None,
        }
    }
}

type Queues = HashMap<String, Vec<QueuedPrompt>>;

pub struct PromptQueue {
    chats: Arc<RwLock<Queues>>,
    path: PathBuf,
    load_error: Option<String>,
}

impl PromptQueue {
    pub fn new(data_dir: &Path) -> Self {
        let path = data_dir.join("prompt_queues.json");
        let loaded = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Queues>(&bytes).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Queues::new()),
            Err(e) => Err(e.to_string()),
        };
        let (mut chats, load_error) = match loaded {
            Ok(chats) => (chats, None),
            Err(error) => (Queues::new(), Some(error)),
        };
        for item in chats.values_mut().flatten() {
            if item.running {
                item.running = false;
                item.interrupted = true;
            }
        }
        Self {
            chats: Arc::new(RwLock::new(chats)),
            path,
            load_error,
        }
    }

    // Publish a mutation only after its durable copy succeeds. Never replay an
    // interrupted claim automatically: the external action may already have run.
    async fn update<T: Send>(
        &self,
        chat: &str,
        change: impl FnOnce(&mut Vec<QueuedPrompt>) -> T + Send,
    ) -> Result<T, String> {
        if let Some(e) = &self.load_error {
            return Err(format!("Cannot read prompt queue: {e}"));
        }
        let mut current = self.chats.clone().write_owned().await;
        let mut next = current.clone();
        let bucket = next.entry(chat.to_owned()).or_default();
        let result = change(bucket);
        if bucket.is_empty() {
            next.remove(chat);
        }
        let path = self.path.clone();
        // Keep the guard in the worker. Cancellation cannot leave memory
        // behind a completed rename or let a newer write overtake it.
        tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
            crate::db::atomic_write(&path, &bytes).map_err(|e| e.to_string())?;
            *current = next;
            Ok::<(), String>(())
        })
        .await
        .map_err(|e| e.to_string())??;
        Ok(result)
    }

    pub async fn try_list(&self, chat: &str) -> Result<Vec<QueuedPrompt>, String> {
        if let Some(error) = &self.load_error {
            return Err(format!("Cannot read prompt queue: {error}"));
        }
        Ok(self.list(chat).await)
    }

    pub async fn list(&self, chat: &str) -> Vec<QueuedPrompt> {
        self.chats
            .read()
            .await
            .get(chat)
            .into_iter()
            .flatten()
            .filter(|item| !item.running)
            .cloned()
            .collect()
    }

    pub async fn add(&self, item: QueuedPrompt) -> Result<Vec<QueuedPrompt>, String> {
        let chat = item.chat_id.clone();
        self.update(&chat, |items| {
            if item.priority == "intervention" {
                items.insert(0, item);
            } else {
                items.push(item);
            }
        })
        .await?;
        Ok(self.list(&chat).await)
    }

    pub async fn remove(&self, chat: &str, id: &str) -> Result<Vec<QueuedPrompt>, String> {
        let removed = self
            .update(chat, |items| {
                let len = items.len();
                items.retain(|i| i.id != id || i.running);
                items.len() != len
            })
            .await?;
        if !removed {
            return Err("Task already claimed or removed".into());
        }
        Ok(self.list(chat).await)
    }

    pub async fn finish(&self, chat: &str, id: &str, accepted: bool) -> Result<(), String> {
        self.update(chat, |items| {
            if let Some(pos) = items.iter().position(|i| i.id == id && i.running) {
                if accepted {
                    items.remove(pos);
                } else {
                    items[pos].running = false;
                    items[pos].interrupted = true;
                }
            }
        })
        .await
    }

    pub async fn take_next(
        &self,
        chat: &str,
        expected: Option<&str>,
    ) -> Result<Option<QueuedPrompt>, String> {
        if self.chats.read().await.get(chat).is_none_or(Vec::is_empty) {
            return Ok(None);
        }
        self.claim(chat, None, None, expected).await
    }

    pub async fn take_specific(
        &self,
        chat: &str,
        id: &str,
    ) -> Result<Option<QueuedPrompt>, String> {
        self.claim(chat, Some(id), None, None).await
    }

    pub async fn take_telegram(
        &self,
        chat: &str,
        target: i64,
    ) -> Result<Option<QueuedPrompt>, String> {
        if self.chats.read().await.get(chat).is_none_or(Vec::is_empty) {
            return Ok(None);
        }
        self.claim(chat, None, Some(target), None).await
    }

    async fn claim(
        &self,
        chat: &str,
        id: Option<&str>,
        target: Option<i64>,
        expected: Option<&str>,
    ) -> Result<Option<QueuedPrompt>, String> {
        self.update(chat, |items| {
            if items.iter().any(|i| i.running) {
                return None;
            }
            let item = match id {
                Some(id) => items.iter_mut().find(|i| i.id == id)?,
                None => items.first_mut().filter(|i| !i.interrupted)?,
            };
            if expected.is_some_and(|id| item.id != id) {
                return None;
            }
            if target.is_some() && item.tg_chat_id != target {
                return None;
            }
            item.running = true;
            Some(item.clone())
        })
        .await
    }

    pub async fn clear(&self, chat: &str) -> Result<Vec<QueuedPrompt>, String> {
        self.update(chat, |items| items.retain(|i| i.running))
            .await?;
        Ok(Vec::new())
    }
}
