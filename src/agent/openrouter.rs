use crate::{agent::ProgressObserver, config::Config};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use openrouter_rs::{
    OpenRouterClient,
    api::chat::{ChatCompletionRequest, Message},
    types::Role,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use uuid::Uuid;

pub const MODEL: &str = "openrouter/free";
const MAX_HISTORY_MESSAGES: usize = 40;
const MAX_TEXT: usize = 2 * 1024 * 1024;

struct Session {
    history: AsyncMutex<Vec<Message>>,
    active: Mutex<bool>,
    cancel: Mutex<Option<oneshot::Sender<()>>>,
}

pub struct OpenRouterBackend {
    cfg: Arc<Config>,
    sessions: AsyncMutex<HashMap<String, Arc<Session>>>,
}

impl OpenRouterBackend {
    pub fn new(cfg: Arc<Config>) -> Self {
        Self {
            cfg,
            sessions: Default::default(),
        }
    }

    pub fn configured(&self) -> bool {
        !self.cfg.openrouter_api_key.trim().is_empty()
    }

    fn validate_model(selected: Option<&str>) -> Result<&'static str> {
        match selected {
            None | Some("") | Some("auto") | Some(MODEL) => Ok(MODEL),
            Some(other) => bail!("OpenRouter 仅允许使用免费模型 {MODEL}，不支持 {other}"),
        }
    }

    fn client(&self) -> Result<OpenRouterClient> {
        let api_key = self.cfg.openrouter_api_key.trim();
        ensure!(
            !api_key.is_empty(),
            "未配置 OPENROUTER_API_KEY，请在当前环境或 .env 中配置"
        );
        OpenRouterClient::builder()
            .api_key(api_key)
            .build()
            .context("无法初始化 OpenRouter 客户端")
    }

    pub async fn create(&self, selected: Option<&str>) -> Result<String> {
        let _ = self.client()?;
        let _ = Self::validate_model(selected)?;
        let raw = Uuid::new_v4().to_string();
        let mut sessions = self.sessions.lock().await;
        if sessions.len() >= 16 {
            if let Some(evict) = sessions
                .iter()
                .find(|(_, s)| !*s.active.lock().unwrap())
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&evict);
            }
        }
        sessions.insert(
            raw.clone(),
            Arc::new(Session {
                history: AsyncMutex::new(Vec::new()),
                active: Mutex::new(false),
                cancel: Mutex::new(None),
            }),
        );
        Ok(raw)
    }

    pub async fn validate(&self, raw: &str) -> Result<()> {
        let _ = self.client()?;
        ensure!(
            self.sessions.lock().await.contains_key(raw),
            "OpenRouter 会话已失效，请用 /new 创建新会话"
        );
        Ok(())
    }

    pub async fn prompt_with_progress(
        &self,
        raw: &str,
        text: &str,
        selected: Option<&str>,
        files: &[Value],
        mut progress: Option<&mut ProgressObserver<'_>>,
    ) -> Result<String> {
        ensure!(
            files.is_empty(),
            "当前 OpenRouter 后端暂不支持图片或附件，请切换 Agent"
        );
        let model = Self::validate_model(selected)?;
        let client = self.client()?;
        let session = self
            .sessions
            .lock()
            .await
            .get(raw)
            .cloned()
            .context("OpenRouter 会话已失效，请用 /new 创建新会话")?;

        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        {
            let mut active = session.active.lock().unwrap();
            ensure!(!*active, "此 Agent 会话已有任务");
            *active = true;
            *session.cancel.lock().unwrap() = Some(cancel_tx);
        }

        let messages = {
            let history = session.history.lock().await;
            let mut msgs = history.clone();
            msgs.push(Message::new(Role::User, text));
            msgs
        };

        let request = ChatCompletionRequest::builder()
            .model(model)
            .messages(messages)
            .build()
            .context("构建 OpenRouter 请求失败")?;

        let run = async {
            let mut stream = client
                .chat()
                .stream(&request)
                .await
                .context("OpenRouter 请求失败")?;
            let mut output = String::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => {
                        bail!("OpenRouter 任务已取消");
                    }
                    item = stream.next() => {
                        let Some(event) = item else {
                            break;
                        };
                        let chunk = event.context("读取 OpenRouter 流式响应失败")?;
                        if let Some(delta) = chunk.choices.first().and_then(|c| c.content()) {
                            if !delta.is_empty() && output.len() + delta.len() <= MAX_TEXT {
                                output.push_str(delta);
                                if let Some(observer) = progress.as_deref_mut() {
                                    observer(&output);
                                }
                            }
                        }
                    }
                }
            }
            let trimmed = output.trim().to_string();
            ensure!(!trimmed.is_empty(), "OpenRouter 未返回有效内容");
            Ok::<String, anyhow::Error>(trimmed)
        };

        let result = tokio::time::timeout(self.cfg.task_timeout, run).await;
        *session.cancel.lock().unwrap() = None;
        *session.active.lock().unwrap() = false;

        match result {
            Ok(Ok(reply)) => {
                let mut history = session.history.lock().await;
                history.push(Message::new(Role::User, text));
                history.push(Message::new(Role::Assistant, reply.as_str()));
                if history.len() > MAX_HISTORY_MESSAGES {
                    let drop_count = history.len() - MAX_HISTORY_MESSAGES;
                    history.drain(0..drop_count);
                }
                Ok(reply)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => bail!("OpenRouter 任务超时，请稍后重试"),
        }
    }

    pub async fn abort(&self, raw: &str) -> Result<()> {
        if let Some(session) = self.sessions.lock().await.get(raw).cloned() {
            if let Some(tx) = session.cancel.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_openrouter_free_model_only() {
        assert_eq!(OpenRouterBackend::validate_model(None).unwrap(), MODEL);
        assert_eq!(OpenRouterBackend::validate_model(Some("")).unwrap(), MODEL);
        assert_eq!(
            OpenRouterBackend::validate_model(Some("auto")).unwrap(),
            MODEL
        );
        assert_eq!(
            OpenRouterBackend::validate_model(Some("openrouter/free")).unwrap(),
            MODEL
        );
        assert!(OpenRouterBackend::validate_model(Some("openai/gpt-4o")).is_err());
        assert!(OpenRouterBackend::validate_model(Some("anthropic/claude-3.5-sonnet")).is_err());
    }

    #[tokio::test]
    async fn requires_api_key_and_tracks_sessions() -> Result<()> {
        let mut cfg = Config::fixture();
        cfg.openrouter_api_key.clear();
        let backend = OpenRouterBackend::new(Arc::new(cfg.clone()));
        assert!(!backend.configured());
        assert!(backend.create(None).await.is_err());

        cfg.openrouter_api_key = "sk-or-test".into();
        let backend = OpenRouterBackend::new(Arc::new(cfg));
        assert!(backend.configured());
        let id = backend.create(Some("openrouter/free")).await?;
        backend.validate(&id).await?;
        assert!(backend.validate("missing").await.is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires live OPENROUTER_API_KEY and network access"]
    async fn live_openrouter_free_smoke() -> Result<()> {
        let mut cfg = Config::fixture();
        cfg.openrouter_api_key = std::env::var("OPENROUTER_API_KEY")?;
        let backend = OpenRouterBackend::new(Arc::new(cfg));
        let id = backend.create(Some("openrouter/free")).await?;
        let reply = backend
            .prompt_with_progress(&id, "Reply with OK only.", Some("openrouter/free"), &[], None)
            .await?;
        assert!(!reply.trim().is_empty());
        Ok(())
    }
}
