use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub enum AiProvider {
    Anthropic { api_key: String },
    OpenAi { api_key: String },
    Ollama { url: String, model: String },
}

#[derive(Debug, Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    temperature: f32,
    system: String,
    messages: Vec<Message>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Message {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    content: Vec<ContentBlock>,
}

#[derive(Debug, Deserialize)]
struct ContentBlock {
    text: Option<String>,
}

/// Cap an error response body so a large HTML error page from a proxy or
/// gateway does not flood the chat pane. Truncates on a char boundary.
fn truncate_error_body(body: &str) -> String {
    const MAX_CHARS: usize = 500;
    match body.char_indices().nth(MAX_CHARS) {
        Some((byte_index, _)) => format!("{}… (truncated)", &body[..byte_index]),
        None => body.to_string(),
    }
}

fn api_error(status: u16, body: &str) -> anyhow::Error {
    anyhow::anyhow!("AI API error ({}): {}", status, truncate_error_body(body))
}

fn parse_json_body<T: serde::de::DeserializeOwned>(body: &str) -> Result<T> {
    serde_json::from_str(body).map_err(|e| {
        if e.is_syntax() || e.is_eof() {
            anyhow::anyhow!("AI API returned a response that isn't JSON")
        } else {
            anyhow::anyhow!(
                "AI API returned a response in an unexpected format: {}",
                truncate_error_body(body)
            )
        }
    })
}

fn parse_anthropic_response(status: u16, body: &str) -> Result<String> {
    if !(200..300).contains(&status) {
        return Err(api_error(status, body));
    }

    let parsed: AnthropicResponse = parse_json_body(body)?;
    Ok(parsed
        .content
        .first()
        .and_then(|c| c.text.clone())
        .unwrap_or_default()
        .trim()
        .to_string())
}

fn parse_openai_response(status: u16, body: &str) -> Result<String> {
    if !(200..300).contains(&status) {
        return Err(api_error(status, body));
    }

    let data: serde_json::Value = parse_json_body(body)?;
    data.get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|content| !content.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("AI API response did not include an answer"))
}

fn parse_ollama_response(status: u16, body: &str) -> Result<String> {
    if !(200..300).contains(&status) {
        return Err(api_error(status, body));
    }

    let data: serde_json::Value = parse_json_body(body)?;
    data.get("response")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|content| !content.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("AI API response did not include an answer"))
}

/// Build a reqwest client with sensible timeouts to prevent hanging.
fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()?)
}

impl AiProvider {
    pub fn from_config(provider: &str, config: &crate::config::AppConfig) -> Result<Self> {
        match provider {
            "anthropic" => {
                let key = config
                    .anthropic_api_key
                    .clone()
                    .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "ANTHROPIC_API_KEY not set. Set it via environment variable \
                             or in ~/.config/querywise/config.toml"
                        )
                    })?;
                Ok(AiProvider::Anthropic { api_key: key })
            }
            "openai" => {
                let key = config
                    .openai_api_key
                    .clone()
                    .or_else(|| std::env::var("OPENAI_API_KEY").ok())
                    .ok_or_else(|| anyhow::anyhow!("OPENAI_API_KEY not set"))?;
                Ok(AiProvider::OpenAi { api_key: key })
            }
            "ollama" => {
                let url = config
                    .ollama_url
                    .clone()
                    .unwrap_or_else(|| "http://localhost:11434".to_string());
                let model = config
                    .ollama_model
                    .clone()
                    .or_else(|| std::env::var("OLLAMA_MODEL").ok())
                    .unwrap_or_else(|| "llama3".to_string());
                Ok(AiProvider::Ollama { url, model })
            }
            _ => Err(anyhow::anyhow!("Unknown AI provider: {}", provider)),
        }
    }

    pub async fn generate(&self, system: &str, user_message: &str) -> Result<String> {
        match self {
            AiProvider::Anthropic { api_key } => {
                let client = http_client()?;
                let body = AnthropicRequest {
                    model: "claude-sonnet-4-20250514".to_string(),
                    max_tokens: 2048,
                    temperature: 0.0,
                    system: system.to_string(),
                    messages: vec![Message {
                        role: "user".to_string(),
                        content: user_message.to_string(),
                    }],
                };

                let resp = client
                    .post("https://api.anthropic.com/v1/messages")
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01")
                    .header("content-type", "application/json")
                    .json(&body)
                    .send()
                    .await?;

                let status = resp.status().as_u16();
                let text = resp.text().await?;
                parse_anthropic_response(status, &text)
            }

            AiProvider::OpenAi { api_key } => {
                let client = http_client()?;
                let body = serde_json::json!({
                    "model": "gpt-4o",
                    "temperature": 0.0,
                    "max_tokens": 2048,
                    "messages": [
                        {"role": "system", "content": system},
                        {"role": "user", "content": user_message}
                    ]
                });

                let resp = client
                    .post("https://api.openai.com/v1/chat/completions")
                    .header("Authorization", format!("Bearer {}", api_key))
                    .json(&body)
                    .send()
                    .await?;

                let status = resp.status().as_u16();
                let text = resp.text().await?;
                parse_openai_response(status, &text)
            }

            AiProvider::Ollama { url, model } => {
                let client = http_client()?;
                let body = serde_json::json!({
                    "model": model,
                    "stream": false,
                    "system": system,
                    "prompt": user_message
                });

                let resp = client
                    .post(format!("{}/api/generate", url))
                    .json(&body)
                    .send()
                    .await?;

                let status = resp.status().as_u16();
                let text = resp.text().await?;
                parse_ollama_response(status, &text)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_anthropic_response, parse_ollama_response, parse_openai_response};

    #[test]
    fn anthropic_success_returns_trimmed_content() {
        let body = r#"{"content":[{"text":"  SELECT 1;  "}]}"#;

        assert_eq!(parse_anthropic_response(200, body).unwrap(), "SELECT 1;");
    }

    #[test]
    fn http_error_body_is_truncated_for_all_providers() {
        // Multi-byte chars also cover truncation on a char boundary.
        let body = "あ".repeat(600);
        for parse in [
            parse_anthropic_response,
            parse_openai_response,
            parse_ollama_response,
        ] {
            let error = parse(502, &body).unwrap_err().to_string();
            assert_eq!(
                error,
                format!("AI API error (502): {}… (truncated)", "あ".repeat(500))
            );
        }
    }

    #[test]
    fn non_json_success_body_explains_the_problem_for_all_providers() {
        for parse in [
            parse_anthropic_response,
            parse_openai_response,
            parse_ollama_response,
        ] {
            let error = parse(200, "<html>proxy error</html>").unwrap_err();
            assert_eq!(
                error.to_string(),
                "AI API returned a response that isn't JSON"
            );
        }
    }

    #[test]
    fn anthropic_wrong_shape_json_reports_unexpected_format() {
        for body in [
            r#"{"content":"x"}"#,
            r#"{"type":"error","error":{"message":"overloaded"}}"#,
        ] {
            let error = parse_anthropic_response(200, body).unwrap_err().to_string();
            assert_eq!(
                error,
                format!("AI API returned a response in an unexpected format: {body}")
            );
        }
    }

    #[test]
    fn openai_success_returns_trimmed_content() {
        let body = r#"{"choices":[{"message":{"content":"  SELECT 1;  "}}]}"#;

        assert_eq!(parse_openai_response(200, body).unwrap(), "SELECT 1;");
    }

    #[test]
    fn openai_http_error_preserves_api_message() {
        let error = parse_openai_response(401, r#"{"error":{"message":"bad key"}}"#)
            .unwrap_err()
            .to_string();

        assert_eq!(
            error,
            r##"AI API error (401): {"error":{"message":"bad key"}}"##
        );
    }

    #[test]
    fn openai_missing_choices_is_an_error() {
        let error = parse_openai_response(200, r#"{"error":"rate limited"}"#)
            .unwrap_err()
            .to_string();

        assert_eq!(error, "AI API response did not include an answer");
    }

    #[test]
    fn openai_rejects_blank_answers() {
        for content in ["", " \t\n"] {
            let body = serde_json::json!({"choices": [{"message": {"content": content}}]});
            let error = parse_openai_response(200, &body.to_string()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "AI API response did not include an answer"
            );
        }
    }

    #[test]
    fn ollama_rejects_blank_answers() {
        for response in ["", " \t\n"] {
            let body = serde_json::json!({"response": response});
            let error = parse_ollama_response(200, &body.to_string()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "AI API response did not include an answer"
            );
        }
    }

    #[test]
    fn ollama_success_returns_trimmed_response() {
        let body = r#"{"response":"  SELECT 1;  "}"#;

        assert_eq!(parse_ollama_response(200, body).unwrap(), "SELECT 1;");
    }

    #[test]
    fn ollama_error_response_is_not_an_empty_answer() {
        let error = parse_ollama_response(200, r#"{"error":"model not found"}"#)
            .unwrap_err()
            .to_string();

        assert_eq!(error, "AI API response did not include an answer");
    }
}
