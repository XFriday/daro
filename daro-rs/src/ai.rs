//! AI 能力（OpenAI 兼容 Chat Completions）。
//!
//! 只依赖 ureq + serde，不碰 gpui：既能独立测试，也能被主程序与后台进程共用。
//! 配置（base_url / model / api_key）存在数据目录的 `ai.json`，api_key 只落本地，
//! 不随连接文件导出、不进 MCP。
//!
//! 支持任何 OpenAI 兼容端点：OpenAI、DeepSeek、通义、Moonshot、
//! 本地 Ollama(/v1/chat/completions) 等，只需改 base_url + model。

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 默认指向本机 Ollama；用户在选项 → AI 助手里改成任意 OpenAI 兼容地址。
const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434/v1";
const DEFAULT_MODEL: &str = "qwen2.5";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    /// 单次请求超时秒数
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_timeout() -> u64 {
    120
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            model: DEFAULT_MODEL.to_string(),
            api_key: String::new(),
            timeout_secs: default_timeout(),
        }
    }
}

impl Config {
    /// 读配置；文件缺失 / 坏掉退回默认值（不抛错，保证 UI 永远能开）。
    pub fn load() -> Self {
        let path = config_path();
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("建数据目录失败：{e}"))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // 先写临时文件再改名，避免断电写坏配置
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("写配置失败：{e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("保存配置失败：{e}"))
    }

    /// 拼出 chat/completions 的完整 URL（兼容用户填不填末尾斜杠）。
    pub fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    pub fn configured(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.model.trim().is_empty()
    }
}

pub fn config_path() -> PathBuf {
    crate::data_dir().join("ai.json")
}

/// 一条对话消息；role 取 "system" / "user" / "assistant"。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: text.into(),
        }
    }
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: text.into(),
        }
    }
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: text.into(),
        }
    }
}

/// 发给 /chat/completions 的请求体。
#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    stream: bool,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: RespMessage,
}

#[derive(Deserialize)]
struct RespMessage {
    content: Option<String>,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: Option<ErrDetail>,
}

#[derive(Deserialize)]
struct ErrDetail {
    message: Option<String>,
}

/// 调一次 Chat Completions，返回 assistant 的正文；失败返回中文原因。
pub fn chat(cfg: &Config, messages: &[Message]) -> Result<String, String> {
    if !cfg.configured() {
        return Err("请先在 选项 → AI 助手 填好接口地址与模型".to_string());
    }
    let body = serde_json::to_string(&ChatRequest {
        model: cfg.model.trim(),
        messages,
        temperature: Some(0.2),
        stream: false,
    })
    .map_err(|e| format!("序列化请求失败：{e}"))?;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(cfg.timeout_secs)))
        .timeout_connect(Some(Duration::from_secs(15)))
        .build()
        .into();

    let url = cfg.chat_url();
    let mut req = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json");
    if !cfg.api_key.trim().is_empty() {
        req = req.header("Authorization", &format!("Bearer {}", cfg.api_key.trim()));
    }
    let mut resp = req
        .send(body)
        .map_err(|e| format!("请求 AI 服务失败：{e}"))?;
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("读取 AI 响应失败：{e}"))?;

    // 成功响应取 choices[0].message.content；失败响应尽量把服务端 message 带出来
    match serde_json::from_str::<ChatResponse>(&text) {
        Ok(parsed) => parsed
            .choices
            .first()
            .and_then(|c| c.message.content.clone())
            .ok_or_else(|| "AI 服务返回了空内容".to_string()),
        Err(_) => {
            let detail = serde_json::from_str::<ErrorResponse>(&text)
                .ok()
                .and_then(|e| e.error.and_then(|d| d.message))
                .unwrap_or_else(|| text.chars().take(200).collect());
            Err(format!("AI 服务返回错误：{detail}"))
        }
    }
}

/// 给 SQL 编辑器的「询问 AI」拼 system 提示：只让它产出 SQL 与简短说明，
/// 不执行任何写操作（执行权永远在用户手里）。
pub fn sql_system_prompt(dialect: &str) -> String {
    format!(
        "你是 {dialect} 数据库专家。用户会描述想要的查询或表结构。\
         只输出可直接执行的 SQL，必要时附一句简短说明；不要编造不存在的表或字段。\
         涉及 DELETE / UPDATE / DROP 时在说明里提醒用户先备份。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_url_normalizes_trailing_slash() {
        let cfg = Config {
            base_url: "https://api.example.com/v1/".into(),
            ..Config::default()
        };
        assert_eq!(
            cfg.chat_url(),
            "https://api.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn default_config_points_to_local_ollama() {
        let cfg = Config::default();
        assert!(cfg.base_url.contains("11434"));
        assert!(cfg.configured());
    }

    #[test]
    fn empty_config_is_not_configured() {
        let cfg = Config {
            base_url: String::new(),
            ..Config::default()
        };
        assert!(!cfg.configured());
    }

    #[test]
    fn message_constructors_set_roles() {
        assert_eq!(Message::user("x").role, "user");
        assert_eq!(Message::system("x").role, "system");
        assert_eq!(Message::assistant("x").role, "assistant");
    }

    #[test]
    fn sql_prompt_names_dialect() {
        assert!(sql_system_prompt("PostgreSQL").contains("PostgreSQL"));
    }
}
